// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STORAGE_F2FS_LAYOUT_H_
#define SRC_STORAGE_F2FS_LAYOUT_H_

#include <lib/syslog/cpp/macros.h>
#include <limits.h>
#include <stddef.h>
#include <stdint.h>

#include <bit>
#include <span>
#include <type_traits>
#include <utility>

#include <safemath/checked_math.h>

namespace f2fs {

// An integer that f2fs keeps in little endian on a device. It converts the integer to and from the
// byte order of the host when it is read or written, so that the code using the on-disk layout
// below does not need to.
template <typename T>
class LittleEndian {
 public:
  LittleEndian() = default;
  // NOLINTNEXTLINE(google-explicit-constructor, misc-explicit-constructor)
  constexpr LittleEndian(T value) : raw_(ToOrFromHost(value)) {}
  // NOLINTNEXTLINE(google-explicit-constructor, misc-explicit-constructor)
  constexpr operator T() const { return ToOrFromHost(raw_); }
  // It is for where the type of the integer has to be T, such as an argument of a template.
  constexpr T get() const { return ToOrFromHost(raw_); }

  constexpr LittleEndian &operator+=(T value) { return *this = static_cast<T>(*this + value); }
  constexpr LittleEndian &operator|=(T value) { return *this = static_cast<T>(*this | value); }
  constexpr LittleEndian &operator&=(T value) { return *this = static_cast<T>(*this & value); }

 private:
  static constexpr T ToOrFromHost(T value) {
    if constexpr (std::endian::native == std::endian::little) {
      return value;
    } else {
      return std::byteswap(value);
    }
  }

  T raw_;
} __attribute__((packed));

using Le16 = LittleEndian<uint16_t>;
using Le32 = LittleEndian<uint32_t>;
using Le64 = LittleEndian<uint64_t>;
static_assert(sizeof(Le16) == sizeof(uint16_t) && alignof(Le16) == 1);
static_assert(sizeof(Le32) == sizeof(uint32_t) && alignof(Le32) == 1);
static_assert(sizeof(Le64) == sizeof(uint64_t) && alignof(Le64) == 1);

constexpr uint32_t kBlockSize = 4096;  // F2fs block size in byte
constexpr uint32_t kBitsPerByte = 8;
constexpr uint32_t kShiftForBitSize = 3;

constexpr uint64_t kSuperOffset = 1024;     // byte-size offset
constexpr uint32_t kMinLogSectorSize = 9;   // 9 bits for 512 byte
constexpr uint32_t kMaxLogSectorSize = 12;  // 12 bits for 4096 byte
constexpr int kMaxExtension = 64;           // # of extension entries

// Superblock location.
constexpr size_t kSuperblockStart = 0;
constexpr size_t kSuperblockCopies = 2;

// for mkfs
constexpr uint16_t kMajorVersion = 1;
constexpr uint16_t kMinorVersion = 0;

constexpr uint64_t kODirectory = 0x00004000;
constexpr uint64_t kOEonly = 0x00000040;
constexpr uint64_t kOWronly = 0x00000080;
constexpr uint64_t kORdonly = 0x00000100;

constexpr uint32_t kNumberOfCheckpointPack = 2;

constexpr uint32_t kDefaultSectorSize = 512;
constexpr uint32_t kDefaultSectorsPerBlock = 8;
constexpr uint32_t kDefaultLogBlocksPerSegment = 9;
constexpr uint32_t kDefaultBlocksPerSegment = 1 << kDefaultLogBlocksPerSegment;
constexpr uint32_t kDefaultSegmentsPerSection = 1;
constexpr uint32_t kDefaultSegmentSize =
    kDefaultSectorsPerBlock * kDefaultSectorSize * kDefaultBlocksPerSegment;
constexpr uint32_t kCpBlockSize = (kDefaultSectorSize * kDefaultSectorsPerBlock);
constexpr uint32_t kVolumeLabelLength = 16;
// At least, it requires six reserved sections to preallocate the next sections of all levels of
// temperature as well as two reserved sections to which the valid blocks of a gc victim migrate.
constexpr uint32_t kMinReservedSectionsForGc = 8;
// It requires at least 8 segments (sb + ssa + (ckpt + sit + nat) * 2) for its metadata
constexpr uint32_t kMinMetaSegments = 8;
constexpr uint32_t kDefaultOpRatio = 4;

// For further optimization on multi-head logs, on-disk layout supports maximum
// 16 logs by default. The number, 16, is expected to cover all the cases
// enoughly. The implementaion currently uses no more than 6 logs.
// Half the logs are used for nodes, and the other half are used for data.
constexpr int kMaxActiveLogs = 16;
constexpr int kMaxActiveNodeLogs = 8;
constexpr int kMaxActiveDataLogs = 8;

// By default, there are 6 active log areas across the whole main area.
// When considering hot and cold data separation to reduce cleaning overhead,
// we split 3 for data logs and 3 for node logs as hot, warm, and cold types,
// respectively.
// In the current design, you should not change the numbers intentionally.
// Instead, as a mount option such as active_logs=x, you can use 2, 4, and 6
// logs individually according to the underlying devices. (default: 6)
// Just in case, on-disk layout covers maximum 16 logs that consist of 8 for
// data and 8 for node logs.
constexpr int kNrCursegDataType = 3;
constexpr int kNrCursegNodeType = 3;
constexpr int kNrCursegType = kNrCursegDataType + kNrCursegNodeType;

enum class CursegType {
  kCursegHotData = 0,  // directory entry blocks
  kCursegWarmData,     // data blocks
  kCursegColdData,     // multimedia or GCed data blocks
  kCursegHotNode,      // direct node blocks of directory files
  kCursegWarmNode,     // direct node blocks of normal files
  kCursegColdNode,     // indirect node blocks
  kNoCheckType
};

// In VictimSelPolicy, there are two block allocation types.
// LFS writes data sequentially with cleaning operations.
// SSR (Slack Space Recycle) reuses obsolete space without cleaning operations.
enum class AllocType : uint8_t { kLFS = 0, kSSR };

constexpr uint32_t kMinVolumeSegments =
    kMinMetaSegments + kMinReservedSectionsForGc + kNrCursegType;

struct Superblock {
  Le32 magic = 0;                  // Magic Number
  Le16 major_ver = 0;              // Major Version
  Le16 minor_ver = 0;              // Minor Version
  Le32 log_sectorsize = 0;         // log2 sector size in bytes
  Le32 log_sectors_per_block = 0;  // log2 # of sectors per block
  Le32 log_blocksize = 0;          // log2 block size in bytes
  Le32 log_blocks_per_seg = 0;     // log2 # of blocks per segment
  Le32 segs_per_sec = 0;           // # of segments per section
  Le32 secs_per_zone = 0;          // # of sections per zone
  Le32 checksum_offset = 0;        // checksum offset inside super block
  Le64 block_count = 0;            // total # of user blocks
  Le32 section_count = 0;          // total # of sections
  Le32 segment_count = 0;          // total # of segments
  Le32 segment_count_ckpt = 0;     // # of segments for checkpoint
  Le32 segment_count_sit = 0;      // # of segments for SIT
  Le32 segment_count_nat = 0;      // # of segments for NAT
  Le32 segment_count_ssa = 0;      // # of segments for SSA
  Le32 segment_count_main = 0;     // # of segments for main area
  Le32 segment0_blkaddr = 0;       // start block address of segment 0
  Le32 cp_blkaddr = 0;             // start block address of checkpoint
  Le32 sit_blkaddr = 0;            // start block address of SIT
  Le32 nat_blkaddr = 0;            // start block address of NAT
  Le32 ssa_blkaddr = 0;            // start block address of SSA
  Le32 main_blkaddr = 0;           // start block address of main area
  Le32 root_ino = 0;               // root inode number
  Le32 node_ino = 0;               // node inode number
  Le32 meta_ino = 0;               // meta inode number
  uint8_t uuid[16] = {
      0,
  };  // 128-bit uuid for volume
  Le16 volume_name[512] = {};                     // volume name
  Le32 extension_count = 0;                       // # of extensions below
  uint8_t extension_list[kMaxExtension][8] = {};  // extension array
  Le32 cp_payload = 0;                            // # of checkpoint trailing blocks for SIT bitmap
} __attribute__((packed));

// For checkpoint
enum class CpFlag {
  kCpCrcRecoveryFlag = 0x40,
  kCpErrorFlag = 0x8,
  kCpCompactSumFlag = 0x4,
  kCpOrphanPresentFlag = 0x2,
  kCpUmountFlag = 0x1,
};

struct Checkpoint {
  Le64 checkpoint_ver = 0;          // checkpoint block version number
  Le64 user_block_count = 0;        // # of user blocks
  Le64 valid_block_count = 0;       // # of valid blocks in main area
  Le32 rsvd_segment_count = 0;      // # of reserved segments for gc
  Le32 overprov_segment_count = 0;  // # of overprovision segments
  Le32 free_segment_count = 0;      // # of free segments in main area

  // information of current node segments
  Le32 cur_node_segno[kMaxActiveNodeLogs];
  Le16 cur_node_blkoff[kMaxActiveNodeLogs];
  // information of current data segments
  Le32 cur_data_segno[kMaxActiveDataLogs];
  Le16 cur_data_blkoff[kMaxActiveDataLogs];
  Le32 ckpt_flags = 0;                 // Flags : umount and journal_present
  Le32 cp_pack_total_block_count = 0;  // total # of one cp pack
  Le32 cp_pack_start_sum = 0;          // start block number of data summary
  Le32 valid_node_count = 0;           // Total number of valid nodes
  Le32 valid_inode_count = 0;          // Total number of valid inodes
  Le32 next_free_nid = 0;              // Next free node number
  Le32 sit_ver_bitmap_bytesize = 0;    // Default value 64
  Le32 nat_ver_bitmap_bytesize = 0;    // Default value 256
  Le32 checksum_offset = 0;            // checksum offset inside cp block
  Le64 elapsed_time = 0;               // mounted time
  // allocation type of current segment
  uint8_t alloc_type[kMaxActiveLogs];

  // SIT/NAT version bitmap
  uint8_t sit_nat_version_bitmap[1];
  static constexpr uint32_t GetHeaderByteSize() { return sizeof(Checkpoint) - 1; }
} __attribute__((packed));

constexpr uint32_t kChecksumOffset = kBlockSize - sizeof(uint32_t);
constexpr size_t kMaxBitmapBytes = kChecksumOffset - Checkpoint::GetHeaderByteSize();

inline uint64_t VersionBitmapByteSize(uint32_t segment_count, uint32_t log_blocks_per_seg) {
  return (uint64_t{segment_count} / 2 << log_blocks_per_seg) / 8;
}

// For orphan inode management
constexpr uint16_t kOrphansPerBlock = 1020;

struct OrphanBlock {
  Le32 ino[kOrphansPerBlock];  // inode numbers
  Le32 reserved = 0;           // reserved
  Le16 blk_addr = 0;           // block index in current CP
  Le16 blk_count = 0;          // Number of orphan inode blocks in CP
  Le32 entry_count = 0;        // Total number of orphan nodes in current CP
  Le32 check_sum = 0;          // CRC32 for orphan inode block
} __attribute__((packed));

// For NODE structure
struct Extent {
  Le32 fofs = 0;      // start file offset of the extent
  Le32 blk_addr = 0;  // start block address of the extent
  Le32 len = 0;       // length of the extent
} __attribute__((packed));

constexpr uint32_t kMaxNameLen = NAME_MAX;
constexpr int kAddrsPerInode = 923;   // Address Pointers in an Inode
constexpr int kNidsPerInode = 5;      // Node IDs in an Inode
constexpr int kAddrsPerBlock = 1018;  // Address Pointers in a Direct Block
constexpr int kNidsPerBlock = 1018;   // Node IDs in an Indirect Block

constexpr uint32_t kDentrySlotLen = 8;  // One directory entry slot covers 8bytes-long file name

constexpr uint8_t kInlineStartOffset = 1;  // start offset of inline dentries
constexpr uint8_t kInlineXattrAddrs = 50;  // 200 bytes for inline xattrs
constexpr uint8_t kInlineXattr = 0x01;     // file inline xattr flag
constexpr uint8_t kInlineData = 0x02;      // file inline data flag
constexpr uint8_t kInlineDentry = 0x04;    // file inline dentry flag
constexpr uint8_t kDataExist = 0x08;       // file inline data exist flag
constexpr uint8_t kExtraAttr = 0x20;       // file having extra attribute

struct Inode {
  Le16 i_mode = 0;              // file mode
  uint8_t i_advise = 0;         // file hints
  uint8_t i_inline = 0;         // file inline flags
  Le32 i_uid = 0;               // user ID
  Le32 i_gid = 0;               // group ID
  Le32 i_links = 0;             // links count
  Le64 i_size = 0;              // file size in bytes
  Le64 i_blocks = 0;            // file size in blocks
  Le64 i_atime = 0;             // access time
  Le64 i_ctime = 0;             // change time
  Le64 i_mtime = 0;             // modification time
  Le32 i_atime_nsec = 0;        // access time in nano scale
  Le32 i_ctime_nsec = 0;        // change time in nano scale
  Le32 i_mtime_nsec = 0;        // modification time in nano scale
  Le32 i_generation = 0;        // file version (for NFS)
  Le32 i_current_depth = 0;     // only for directory depth
  Le32 i_xattr_nid = 0;         // nid to save xattr
  Le32 i_flags = 0;             // file attributes
  Le32 i_pino = 0;              // parent inode number
  Le32 i_namelen = 0;           // file name length
  uint8_t i_name[kMaxNameLen];  // file name for SPOR
  uint8_t i_dir_level = 0;      // dentry_level for large dir

  Extent i_ext;  // caching a largest extent

  union {
    struct {
      Le16 i_extra_isize;        // extra inode attribute size in bytes
      Le16 i_inline_xattr_size;  // inline xattr size
    };
    Le32 i_addr[kAddrsPerInode];  // Pointers to data blocks
  };

  Le32 i_nid[kNidsPerInode];  // direct(2), indirect(2), double_indirect(1) node id

  // They check the fields that f2fs reads from a device before it trusts them. They do not
  // change the inode.
  bool IsValidInlineLayout() const;
  bool IsValidInlineData() const;
  // The size of the inline area in bytes. The inode should have a valid inline layout.
  uint32_t MaxInlineData() const;
} __attribute__((packed));

// Span of the extra attribute fields Linux f2fs defines, from i_extra_isize through
// i_extra_end: i_extra_isize(2) + i_inline_xattr_size(2) + i_projid(4) + i_inode_checksum(4)
// + i_crtime(8) + i_crtime_nsec(4) + i_compr_blocks(8) + i_compress_algorithm(1) +
// i_log_cluster_size(1) + i_compress_flag(2). Keep in sync with upstream
// F2FS_TOTAL_EXTRA_ATTR_SIZE, which grows whenever a field is added there.
constexpr uint16_t kMaxExtraAttrSize = 36;
constexpr uint16_t kMinExtraAttrSize = sizeof(uint32_t);

// |i_extra_isize| shifts the start of the block address array an inode carries and
// |i_inline_xattr_size| shrinks its end, so together they decide how many entries
// VnodeF2fs::GetAddrsPerInode() reports. This mirrors the checks Linux f2fs runs on both
// fields when it loads an inode, before any later code trusts them.
inline bool Inode::IsValidInlineLayout() const {
  if (!(i_inline & kExtraAttr)) {
    return true;
  }
  const uint16_t extra_isize = i_extra_isize;
  if (extra_isize < kMinExtraAttrSize || extra_isize > kMaxExtraAttrSize ||
      extra_isize % sizeof(uint32_t)) {
    FX_LOGS(WARNING) << "inode reserves " << extra_isize
                     << " bytes for its extra attributes, outside [" << kMinExtraAttrSize << ", "
                     << kMaxExtraAttrSize << "] or not a multiple of " << sizeof(uint32_t);
    return false;
  }
  // Linux lets an image choose this size (its flexible inline xattr feature); this
  // implementation always reserves kInlineXattrAddrs entries, so any other size describes a
  // layout it cannot honor.
  if (i_inline & kInlineXattr) {
    const uint16_t inline_xattr_size = i_inline_xattr_size;
    if (inline_xattr_size != kInlineXattrAddrs) {
      FX_LOGS(WARNING) << "inode reserves " << inline_xattr_size
                       << " address entries for its inline xattr, and this implementation "
                          "reserves "
                       << kInlineXattrAddrs;
      return false;
    }
  }
  return true;
}

// An inode keeps inline data only when its size fits in the inline area. This mirrors
// f2fs_sanity_check_inline_data() that Linux f2fs runs when it loads an inode, which does not
// check an inode that has blocks. |inode| should have a valid inline layout.
inline bool Inode::IsValidInlineData() const {
  if (!(i_inline & kInlineData)) {
    return true;
  }
  // |i_blocks| counts the inode block and the xattr block.
  bool has_blocks = i_blocks > (i_xattr_nid ? 2U : 1U);
  for (const Le32 &nid : i_nid) {
    has_blocks |= nid != 0;
  }
  if (!has_blocks && i_size > MaxInlineData()) {
    FX_LOGS(WARNING) << "inode keeps inline data, and its size " << i_size
                     << " is bigger than the inline area of " << MaxInlineData() << " bytes";
    return false;
  }
  return true;
}

struct DirectNode {
  Le32 addr[kAddrsPerBlock];  // array of data block address
} __attribute__((packed));

struct IndirectNode {
  Le32 nid[kNidsPerBlock];  // array of data block address
} __attribute__((packed));

enum class BitShift { kColdBitShift = 0, kFsyncBitShift, kDentBitShift, kOffsetBitShift };

struct NodeFooter {
  Le32 nid = 0;           // node id
  Le32 ino = 0;           // inode number
  Le32 flag = 0;          // include cold/fsync/dentry marks and offset
  Le64 cp_ver = 0;        // checkpoint version
  Le32 next_blkaddr = 0;  // next node page block address
} __attribute__((packed));

struct Node {
  // can be one of three types: inode, direct, and indirect types
  union {
    Inode i;
    DirectNode dn;
    IndirectNode in;
  };
  NodeFooter footer;
} __attribute__((packed));

// For NAT entries
struct RawNatEntry {
  uint8_t version = 0;  // latest version of cached nat entry
  Le32 ino = 0;         // inode number
  Le32 block_addr = 0;  // block address
} __attribute__((packed));

constexpr uint32_t kNatEntryPerBlock = kBlockSize / sizeof(RawNatEntry);

struct NatBlock {
  RawNatEntry entries[kNatEntryPerBlock];
} __attribute__((packed));

// For SIT entries
//
// Each segment is 2MB in size by default so that a bitmap for validity of
// there-in blocks should occupy 64 bytes, 512 bits.
// Not allow to change this.
constexpr uint32_t kSitVBlockMapSize = 64;
constexpr uint32_t kSitVBlockMapSizeInBit = kSitVBlockMapSize << kShiftForBitSize;

// Note that SitEntry->vblocks has the following bit-field information.
// [15:10] : allocation type such as CURSEG_XXXX_TYPE
// [9:0] : valid block count
constexpr uint16_t kSitVblocksShift = 10;
constexpr uint16_t kSitVblocksMask = (1 << kSitVblocksShift) - 1;

// Note that SitEntry->vblocks has the following bit-field information.
// [15:10] : allocation type such as CURSEG_XXXX_TYPE
// [9:0] : valid block count
constexpr uint16_t kCurSegNull = 0x003f;  // use 6bit - 0x3f

struct SitEntry {
  Le16 vblocks = 0;                      // reference above
  uint8_t valid_map[kSitVBlockMapSize];  // bitmap for valid blocks
  Le64 mtime = 0;                        // segment age for cleaning

  // It checks that the segment type is one of the current segments, and that |valid_map| has as
  // many bits as the number of valid blocks for a segment of |blocks_per_segment| blocks.
  bool IsValid(uint32_t blocks_per_segment) const;
} __attribute__((packed));

constexpr uint32_t kSitEntryPerBlock = kBlockSize / sizeof(SitEntry);
constexpr uint32_t kMaxSitBitmapSize =
    (safemath::CheckLsh<uint32_t>(1, (32 - kDefaultLogBlocksPerSegment)) / kSitEntryPerBlock /
     kBitsPerByte)
        .ValueOrDie();
constexpr uint32_t kMaxCpPayload = (kMaxSitBitmapSize + kBlockSize - 1) / kBlockSize;
static_assert(kMaxCpPayload == 5);

inline uint16_t GetSitVblocks(const SitEntry &raw_sit) { return raw_sit.vblocks & kSitVblocksMask; }
inline uint8_t GetSitType(const SitEntry &raw_sit) {
  return static_cast<uint8_t>((uint32_t{raw_sit.vblocks} & ~uint32_t{kSitVblocksMask}) >>
                              kSitVblocksShift);
}
inline bool SitEntry::IsValid(uint32_t blocks_per_segment) const {
  if (blocks_per_segment > kSitVBlockMapSizeInBit || GetSitType(*this) >= kNrCursegType) {
    return false;
  }
  // |valid_map| keeps the bit of a block from the most significant bit of each byte.
  uint32_t valid_bits = 0;
  for (uint32_t i = 0; i < blocks_per_segment; ++i) {
    if (valid_map[i / kBitsPerByte] & (0x80U >> (i % kBitsPerByte))) {
      ++valid_bits;
    }
  }
  return valid_bits == GetSitVblocks(*this);
}
// It gives |vblocks| of a SitEntry for a segment of |type| that has |valid_blocks| valid blocks.
constexpr uint16_t ToSitVblocks(CursegType type, uint32_t valid_blocks) {
  return static_cast<uint16_t>(
      (static_cast<uint32_t>(std::to_underlying(type)) << kSitVblocksShift) | valid_blocks);
}

struct SitBlock {
  SitEntry entries[kSitEntryPerBlock];
} __attribute__((packed));

// For segment summary
//
// One summary block contains exactly 512 summary entries, which represents
// exactly 2MB segment by default. Not allow to change the basic units.
//
// NOTE : For initializing fields, you must use set_summary
//
// - If data page, nid represents dnode's nid
// - If node page, nid represents the node page's nid.
//
// The ofs_in_node is used by only data page. It represents offset
// from node's page's beginning to get a data block address.
// ex) data_blkaddr = (block_t)(nodepage_start_address + ofs_in_node)

// a summary entry for a 4KB-sized block in a segment
struct Summary {
  Le32 nid = 0;  // parent node id
  union {
    uint8_t reserved[3];
    struct {
      uint8_t version;   // node version number
      Le16 ofs_in_node;  // block index in parent node
    } __attribute__((packed));
  };
} __attribute__((packed));

constexpr uint32_t kEntriesInSum = 512;
constexpr uint32_t kSummarySize = sizeof(Summary);
constexpr uint32_t kSumEntrySize = kSummarySize * kEntriesInSum;

// summary block type, node or data, is stored to the SummaryFooter
constexpr uint8_t kSumTypeNode = 1;
constexpr uint8_t kSumTypeData = 0;

struct SummaryFooter {
  uint8_t entry_type = 0;  // SUM_TYPE_XXX
  Le32 check_sum = 0;      // summary checksum
} __attribute__((packed));

constexpr uint32_t kSumFooterSize = sizeof(SummaryFooter);
constexpr size_t kSumJournalSize = kBlockSize - kSumFooterSize - kSumEntrySize;

inline uint8_t GetSumType(SummaryFooter *footer) { return footer->entry_type; }
inline void SetSumType(SummaryFooter *footer, uint8_t type) { footer->entry_type = type; }

// frequently updated NAT/SIT entries can be stored in the spare area in
// summary blocks
enum class JournalType { kNatJournal = 0, kSitJournal };

struct NatJournalEntry {
  Le32 nid = 0;
  RawNatEntry ne;
} __attribute__((packed));

constexpr size_t kNatJournalEntries = (kSumJournalSize - 2) / sizeof(NatJournalEntry);
constexpr size_t kNatJournalReserved = (kSumJournalSize - 2) % sizeof(NatJournalEntry);
struct NatJournal {
  NatJournalEntry entries[kNatJournalEntries];
  uint8_t reserved[kNatJournalReserved];
} __attribute__((packed));

struct SitJournalEntry {
  Le32 segno = 0;
  SitEntry se;
} __attribute__((packed));

constexpr size_t kSitJournalEntries = (kSumJournalSize - 2) / sizeof(SitJournalEntry);
constexpr size_t kSitJournalReserved = (kSumJournalSize - 2) % sizeof(SitJournalEntry);

struct SitJournal {
  SitJournalEntry entries[kSitJournalEntries];
  uint8_t reserved[kSitJournalReserved];
} __attribute__((packed));

// 4KB-sized summary block structure
struct SummaryBlock {
  Summary entries[kEntriesInSum];
  union {
    Le16 n_nats;
    Le16 n_sits;
  };
  // spare area is used by NAT or SIT journals
  union {
    NatJournal nat_j;
    SitJournal sit_j;
  };
  SummaryFooter footer;

  // They check that the journal has room for the number of its entries. The journal keeps NAT
  // entries in the summary block of the hot data segment, and SIT entries in that of the cold data
  // segment.
  bool HasValidNatJournal() const { return n_nats <= kNatJournalEntries; }
  bool HasValidSitJournal() const { return n_sits <= kSitJournalEntries; }
} __attribute__((packed));

// For directory operations
constexpr uint64_t kDotHash = 0;
constexpr uint64_t kDDotHash = kDotHash;
constexpr uint64_t kMaxHash = (~((0x3ULL) << 62));
constexpr uint64_t kHashColBit = ((0x1ULL) << 63);

// One directory entry slot covers 8bytes-long file name
constexpr uint16_t kNameLen = 8;
constexpr uint16_t kNameLenBits = 3;

inline uint16_t GetDentrySlots(uint16_t namelen) {
  return ((namelen + kNameLen - 1) >> kNameLenBits);
}

// the number of dentry in a block
constexpr uint32_t kNrDentryInBlock = 214;

// MAX level for dir lookup
constexpr uint32_t kMaxDirHashDepth = 63;

constexpr size_t kSizeOfDirEntry = 11;  // by byte
constexpr size_t kSizeOfDentryBitmap = (kNrDentryInBlock + kBitsPerByte - 1) >> kShiftForBitSize;
constexpr size_t kSizeOfReserved =
    kBlockSize - ((kSizeOfDirEntry + kNameLen) * kNrDentryInBlock + kSizeOfDentryBitmap);

// One directory entry slot representing kNameLen-sized file name
struct DirEntry {
  Le32 hash_code = 0;     // hash code of file name
  Le32 ino = 0;           // inode number
  Le16 name_len = 0;      // length of file name
  uint8_t file_type = 0;  // file type
} __attribute__((packed));

// 4KB-sized directory entry block
struct DentryBlock {
  // validity bitmap for directory entries in each block
  uint8_t dentry_bitmap[kSizeOfDentryBitmap];
  uint8_t reserved[kSizeOfReserved];
  DirEntry dentry[kNrDentryInBlock];
  uint8_t filename[kNrDentryInBlock][kNameLen];
} __attribute__((packed));

// The layout of the area of |i_addr| in an inode block. The area keeps the extra attributes, then
// the block addresses or the inline area for the inline data or the inline dentries, and then the
// inline xattrs. Two values decide where they are. A vnode keeps the layout in memory for f2fs, and
// fsck gets it from an inode on a device.
class InodeLayout {
 public:
  // |extra_isize| is the size of the extra attributes in bytes, and |inline_xattr_addrs| is the
  // number of the address entries for the inline xattrs.
  constexpr InodeLayout(size_t extra_isize, size_t inline_xattr_addrs)
      : extra_addrs_(extra_isize / sizeof(uint32_t)), inline_xattr_addrs_(inline_xattr_addrs) {}
  // It gets the values from |inode|, which should have a valid inline layout.
  static InodeLayout FromInode(const Inode &inode);

  // The size of the extra attributes in bytes, and the number of the address entries for the
  // inline xattrs.
  constexpr size_t ExtraISize() const { return extra_addrs_ * sizeof(uint32_t); }
  constexpr size_t InlineXattrAddrs() const { return inline_xattr_addrs_; }

  // The index of the first block address in |i_addr|, and the number of the block addresses.
  constexpr size_t FirstAddrIndex() const { return extra_addrs_; }
  constexpr size_t AddrsPerInode() const {
    if (extra_addrs_ >= kAddrsPerInode || inline_xattr_addrs_ >= kAddrsPerInode - extra_addrs_) {
      return 0;
    }
    return kAddrsPerInode - extra_addrs_ - inline_xattr_addrs_;
  }
  // The inline area starts after the first block address. They are its offset in an inode block
  // and its size in bytes.
  constexpr size_t InlineDataOffset() const { return offsetof(Inode, i_addr) + InlineAreaStart(); }
  constexpr size_t MaxInlineData() const {
    return AddrsPerInode() > kInlineStartOffset
               ? sizeof(uint32_t) * (AddrsPerInode() - kInlineStartOffset)
               : 0;
  }
  // The inline area keeps a bitmap, DirEntry and a name slot for each inline dentry.
  constexpr size_t MaxInlineDentry() const {
    return (MaxInlineData() * kBitsPerByte) /
           (((kSizeOfDirEntry + kDentrySlotLen) * kBitsPerByte) + 1);
  }
  constexpr size_t InlineDentryBitmapSize() const {
    return (MaxInlineDentry() + kBitsPerByte - 1) / kBitsPerByte;
  }

  // The parts of |inode|. They are empty when the values leave no bytes for them.
  std::span<Le32> Addrs(Inode &inode) const { return Addrs<Le32>(inode); }
  std::span<const Le32> Addrs(const Inode &inode) const { return Addrs<const Le32>(inode); }
  std::span<uint8_t> InlineData(Inode &inode) const {
    return InlineArea<uint8_t>(inode, 0, MaxInlineData());
  }
  std::span<const uint8_t> InlineData(const Inode &inode) const {
    return InlineArea<const uint8_t>(inode, 0, MaxInlineData());
  }
  std::span<uint8_t> InlineDentryBitmap(Inode &inode) const {
    return InlineArea<uint8_t>(inode, 0, InlineDentryBitmapSize());
  }
  std::span<const uint8_t> InlineDentryBitmap(const Inode &inode) const {
    return InlineArea<const uint8_t>(inode, 0, InlineDentryBitmapSize());
  }
  std::span<DirEntry> InlineDentries(Inode &inode) const {
    return InlineDentries<DirEntry, uint8_t>(inode);
  }
  std::span<const DirEntry> InlineDentries(const Inode &inode) const {
    return InlineDentries<const DirEntry, const uint8_t>(inode);
  }
  std::span<uint8_t[kDentrySlotLen]> InlineDentryNames(Inode &inode) const {
    return InlineDentryNames<uint8_t[kDentrySlotLen], uint8_t>(inode);
  }
  std::span<const uint8_t[kDentrySlotLen]> InlineDentryNames(const Inode &inode) const {
    return InlineDentryNames<const uint8_t[kDentrySlotLen], const uint8_t>(inode);
  }

 private:
  // The offset of the inline area in |i_addr| in bytes.
  constexpr size_t InlineAreaStart() const {
    return (extra_addrs_ + kInlineStartOffset) * sizeof(uint32_t);
  }

  template <typename Addr, typename I>
  std::span<Addr> Addrs(I &inode) const {
    // |extra_addrs_| can be out of |i_addr| only when the inode has no block address.
    if (AddrsPerInode() == 0) {
      return {};
    }
    return {inode.i_addr + extra_addrs_, AddrsPerInode()};
  }

  // |len| bytes from |offset| of the inline area of |inode|. The callers give only the bytes in
  // the area, which ends where the block addresses end. The area can be out of |i_addr| only when
  // it has no bytes.
  template <typename Byte, typename I>
  std::span<Byte> InlineArea(I &inode, size_t offset, size_t len) const {
    if (len == 0) {
      return {};
    }
    return {reinterpret_cast<Byte *>(inode.i_addr) + InlineAreaStart() + offset, len};
  }

  template <typename Entry, typename Byte, typename I>
  std::span<Entry> InlineDentries(I &inode) const {
    const size_t count = MaxInlineDentry();
    const std::span<Byte> bytes =
        InlineArea<Byte>(inode, MaxInlineData() - (count * (kSizeOfDirEntry + kDentrySlotLen)),
                         count * kSizeOfDirEntry);
    return {reinterpret_cast<Entry *>(bytes.data()), bytes.empty() ? 0 : count};
  }

  template <typename Name, typename Byte, typename I>
  std::span<Name> InlineDentryNames(I &inode) const {
    const size_t count = MaxInlineDentry();
    const std::span<Byte> bytes =
        InlineArea<Byte>(inode, MaxInlineData() - (count * kDentrySlotLen), count * kDentrySlotLen);
    return {reinterpret_cast<Name *>(bytes.data()), bytes.empty() ? 0 : count};
  }

  size_t extra_addrs_;
  size_t inline_xattr_addrs_;
};
static_assert(sizeof(DirEntry) == kSizeOfDirEntry);

inline InodeLayout InodeLayout::FromInode(const Inode &inode) {
  size_t extra_isize = 0;
  size_t inline_xattr_addrs = 0;
  if ((inode.i_inline & kInlineXattr) || (inode.i_inline & kInlineDentry)) {
    inline_xattr_addrs = kInlineXattrAddrs;
  }
  if (inode.i_inline & kExtraAttr) {
    extra_isize = inode.i_extra_isize;
    if (inode.i_inline & kInlineXattr) {
      inline_xattr_addrs = inode.i_inline_xattr_size;
    }
  }
  return InodeLayout(extra_isize, inline_xattr_addrs);
}

inline uint32_t Inode::MaxInlineData() const {
  return static_cast<uint32_t>(InodeLayout::FromInode(*this).MaxInlineData());
}

// file types used in InodeInfo->flags
enum class FileType {
  kFtUnknown,
  kFtRegFile,
  kFtDir,
  kFtChrdev,
  kFtBlkdev,
  kFtFifo,
  kFtSock,
  kFtSymlink,
  kFtMax,
  kFtOrphan,  // used by fsck
};

constexpr uint32_t kHashBits = 8;

// f2fs reads the structs above from the blocks of a device as they are. The checks below fail the
// build when a change, such as a new field or a virtual function, moves their fields.
template <typename T>
inline constexpr bool kIsOnDiskStruct =
    std::is_standard_layout_v<T> && std::is_trivially_copyable_v<T>;
static_assert(kIsOnDiskStruct<Superblock> && sizeof(Superblock) == 1668);
static_assert(kIsOnDiskStruct<Checkpoint> && sizeof(Checkpoint) == 193);
static_assert(kIsOnDiskStruct<OrphanBlock> && sizeof(OrphanBlock) == kBlockSize);
static_assert(kIsOnDiskStruct<Extent> && sizeof(Extent) == 12);
static_assert(kIsOnDiskStruct<Inode> && sizeof(Inode) == 4072);
static_assert(kIsOnDiskStruct<DirectNode> && sizeof(DirectNode) == 4072);
static_assert(kIsOnDiskStruct<IndirectNode> && sizeof(IndirectNode) == 4072);
static_assert(kIsOnDiskStruct<NodeFooter> && sizeof(NodeFooter) == 24);
static_assert(kIsOnDiskStruct<Node> && sizeof(Node) == kBlockSize);
static_assert(kIsOnDiskStruct<RawNatEntry> && sizeof(RawNatEntry) == 9);
static_assert(kIsOnDiskStruct<NatBlock> && sizeof(NatBlock) == 4095);
static_assert(kIsOnDiskStruct<SitEntry> && sizeof(SitEntry) == 74);
static_assert(kIsOnDiskStruct<SitBlock> && sizeof(SitBlock) == 4070);
static_assert(kIsOnDiskStruct<Summary> && sizeof(Summary) == 7);
static_assert(kIsOnDiskStruct<SummaryFooter> && sizeof(SummaryFooter) == 5);
static_assert(kIsOnDiskStruct<NatJournalEntry> && sizeof(NatJournalEntry) == 13);
static_assert(kIsOnDiskStruct<NatJournal> && sizeof(NatJournal) == 505);
static_assert(kIsOnDiskStruct<SitJournalEntry> && sizeof(SitJournalEntry) == 78);
static_assert(kIsOnDiskStruct<SitJournal> && sizeof(SitJournal) == 505);
static_assert(kIsOnDiskStruct<SummaryBlock> && sizeof(SummaryBlock) == kBlockSize);
static_assert(kIsOnDiskStruct<DirEntry> && sizeof(DirEntry) == 11);
static_assert(kIsOnDiskStruct<DentryBlock> && sizeof(DentryBlock) == kBlockSize);

}  // namespace f2fs

#endif  // SRC_STORAGE_F2FS_LAYOUT_H_
