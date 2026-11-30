/*
 * MRV-281 Thin C++ Transport Adapter for 100% Unmodified Upstream MICA2
 * (https://github.com/efficient/mica2, commit d54007c).
 *
 * What runs 100% unmodified from upstream MICA2 on every request:
 *   - mica::processor::Partitions::process(ra)  (3-stage software prefetching pipeline:
 *     prepare -> prefetch_table -> prefetch_pool -> get/set -> retire, stage_gap=2,
 *     strict EREW concurrent_read=false / concurrent_write=false per-core partitioning)
 *   - mica::table::LTable<LossyConfig>          (15-way cache-line-aligned 128 B buckets,
 *     16-bit tag filter, optimistic versioning, move-to-head approx-LRU, in-place overwrite
 *     or circular-log eviction)
 *   - mica::pool::CircularLog                   (double-mapped virtual wrap-around item log)
 *   - mica::util::hash                          (CityHash64)
 *
 * What this thin adapter replaces (replacing DPDK/etcd/HugeTLBFS file manager only):
 *   - MemfdShmAlloc: template Alloc implementation using Linux memfd_create (MFD_HUGETLB
 *     2 MiB hugepages with NUMA MPOL_BIND, fallback to 4 KiB + MADV_HUGEPAGE) providing
 *     the exact double-mapped wrap-around contract CircularLog requires without touching
 *     DPDK's /dev/hugepages files or requiring root.
 *   - BatchRequestAccessor: RequestAccessorInterface feeding 1..=32 host-polled requests
 *     directly into Partitions::process(ra) for both DirectPush and sdp_fair identically.
 */

#include "mrv281_mica2_adapter.h"

#include <cassert>
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <mutex>
#include <vector>

#include <numaif.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef MFD_HUGETLB
#define MFD_HUGETLB 0x0004U
#endif

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wconversion"
#pragma GCC diagnostic ignored "-Wsign-conversion"
#pragma GCC diagnostic ignored "-Wzero-as-null-pointer-constant"
#pragma GCC diagnostic ignored "-Wunused-parameter"
#pragma GCC diagnostic ignored "-Wunused-variable"
#pragma GCC diagnostic ignored "-Wimplicit-fallthrough"
#include "mica/processor/partitions.h"
#include "mica/processor/request_accessor.h"
#include "mica/util/hash.h"
#include "mica/util/lcore.h"
#pragma GCC diagnostic pop

namespace {

class MemfdShmAlloc {
 public:
  static constexpr size_t kInvalidId = std::numeric_limits<size_t>::max();
  static constexpr size_t kPageSize = 2 * 1048576;

  explicit MemfdShmAlloc(bool prefer_hugetlb)
      : prefer_hugetlb_(prefer_hugetlb),
        used_hugetlb_(false),
        used_memory_(0) {}

  ~MemfdShmAlloc() {
    std::lock_guard<std::mutex> g(mu_);
    for (auto& m : mappings_) {
      if (m.ptr != nullptr) {
        ::munmap(m.ptr, m.length);
      }
    }
    mappings_.clear();
    for (auto& e : entries_) {
      if (e.fd >= 0) {
        ::close(e.fd);
        e.fd = -1;
      }
    }
    entries_.clear();
  }

  static size_t roundup(size_t size) {
    return ::mica::util::roundup<kPageSize>(size);
  }

  void* find_free_address(size_t size) {
    size_t aligned_sz = roundup(size);
    size_t reserve_sz = aligned_sz + kPageSize;
    void* raw = ::mmap(nullptr, reserve_sz, PROT_NONE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (raw == MAP_FAILED) return nullptr;

    uintptr_t raw_u = reinterpret_cast<uintptr_t>(raw);
    uintptr_t aligned_u = (raw_u + kPageSize - 1) & ~(kPageSize - 1);
    size_t prefix = aligned_u - raw_u;
    size_t suffix = (raw_u + reserve_sz) - (aligned_u + aligned_sz);
    if (prefix > 0) ::munmap(raw, prefix);
    if (suffix > 0) {
      ::munmap(reinterpret_cast<void*>(aligned_u + aligned_sz), suffix);
    }
    return reinterpret_cast<void*>(aligned_u);
  }

  size_t alloc(size_t length, size_t numa_node) {
    size_t sz = roundup(length);
    if (sz == 0) sz = kPageSize;

    int fd = -1;
    bool is_huge = false;
    if (prefer_hugetlb_) {
      fd = static_cast<int>(::syscall(SYS_memfd_create, "mica2_huge",
                                      static_cast<unsigned int>(MFD_HUGETLB)));
      if (fd >= 0) {
        if (::ftruncate(fd, static_cast<off_t>(sz)) == 0) {
          /* Probe mapping a 2 MiB page to verify hugepages exist on target NUMA node. */
          void* probe = ::mmap(nullptr, sz, PROT_READ | PROT_WRITE,
                               MAP_SHARED, fd, 0);
          if (probe != MAP_FAILED) {
            unsigned long nodemask = 1UL << numa_node;
            long mb = ::mbind(probe, sz, MPOL_BIND, &nodemask,
                              sizeof(nodemask) * 8, MPOL_MF_STRICT | MPOL_MF_MOVE);
            /* Fault every 2 MiB page to verify hugepage budget succeeds cleanly. */
            if (mb == 0) {
              volatile uint8_t* p = static_cast<volatile uint8_t*>(probe);
              for (size_t off = 0; off < sz; off += kPageSize) {
                p[off] = 0;
              }
              ::munmap(probe, sz);
              is_huge = true;
            } else {
              ::munmap(probe, sz);
              ::close(fd);
              fd = -1;
            }
          } else {
            ::close(fd);
            fd = -1;
          }
        } else {
          ::close(fd);
          fd = -1;
        }
      }
    }

    if (fd < 0) {
      fd = static_cast<int>(::syscall(SYS_memfd_create, "mica2_shm", 0U));
      if (fd < 0) {
        std::perror("memfd_create");
        return kInvalidId;
      }
      if (::ftruncate(fd, static_cast<off_t>(sz)) != 0) {
        std::perror("ftruncate");
        ::close(fd);
        return kInvalidId;
      }
    }

    std::lock_guard<std::mutex> g(mu_);
    size_t id = entries_.size();
    entries_.push_back(Entry{fd, sz, numa_node, is_huge, 0, false});
    used_memory_ += sz;
    if (is_huge) used_hugetlb_ = true;
    return id;
  }

  bool schedule_release(size_t entry_id) {
    std::lock_guard<std::mutex> g(mu_);
    if (entry_id >= entries_.size()) return false;
    entries_[entry_id].to_remove = true;
    if (entries_[entry_id].refcount == 0 && entries_[entry_id].fd >= 0) {
      ::close(entries_[entry_id].fd);
      entries_[entry_id].fd = -1;
    }
    return true;
  }

  bool map(size_t entry_id, void* ptr, size_t offset, size_t length) {
    std::lock_guard<std::mutex> g(mu_);
    if (entry_id >= entries_.size()) return false;
    Entry& e = entries_[entry_id];
    if (e.fd < 0) return false;

    void* res = ::mmap(ptr, length, PROT_READ | PROT_WRITE,
                       MAP_SHARED | MAP_FIXED, e.fd,
                       static_cast<off_t>(offset));
    if (res == MAP_FAILED) {
      std::perror("mmap(MAP_FIXED)");
      return false;
    }

    if (!e.is_huge) {
      ::madvise(res, length, MADV_HUGEPAGE);
      unsigned long nodemask = 1UL << e.numa_node;
      (void)::mbind(res, length, MPOL_BIND, &nodemask, sizeof(nodemask) * 8,
                    MPOL_MF_MOVE);
      volatile uint8_t* p = static_cast<volatile uint8_t*>(res);
      for (size_t off = 0; off < length; off += 4096) {
        p[off] = 0;
      }
    } else {
      /* Hugepages already faulted during alloc(); touch PTEs for this alias mapping. */
      volatile uint8_t* p = static_cast<volatile uint8_t*>(res);
      for (size_t off = 0; off < length; off += kPageSize) {
        (void)p[off];
      }
    }

    e.refcount++;
    mappings_.push_back(Mapping{entry_id, res, length});
    return true;
  }

  bool unmap(void* ptr) {
    std::lock_guard<std::mutex> g(mu_);
    for (size_t i = 0; i < mappings_.size(); ++i) {
      if (mappings_[i].ptr == ptr) {
        size_t entry_id = mappings_[i].entry_id;
        ::munmap(mappings_[i].ptr, mappings_[i].length);
        mappings_.erase(mappings_.begin() + static_cast<ptrdiff_t>(i));
        Entry& e = entries_[entry_id];
        if (e.refcount > 0) e.refcount--;
        if (e.to_remove && e.refcount == 0 && e.fd >= 0) {
          ::close(e.fd);
          e.fd = -1;
        }
        return true;
      }
    }
    return false;
  }

  size_t get_memuse() const { return used_memory_; }
  bool used_hugetlb() const { return used_hugetlb_; }

 private:
  struct Entry {
    int fd;
    size_t length;
    size_t numa_node;
    bool is_huge;
    size_t refcount;
    bool to_remove;
  };
  struct Mapping {
    size_t entry_id;
    void* ptr;
    size_t length;
  };

  bool prefer_hugetlb_;
  bool used_hugetlb_;
  size_t used_memory_;
  std::mutex mu_;
  std::vector<Entry> entries_;
  std::vector<Mapping> mappings_;
};

struct MrvCircularLogConfig : public ::mica::pool::BasicCircularLogConfig {
  static constexpr bool kConcurrent = true;
  static constexpr bool kVerbose = false;
  typedef MemfdShmAlloc Alloc;
};

struct MrvLTableConfig : public ::mica::table::BasicLossyLTableConfig {
  static constexpr bool kConcurrent = true;
  static constexpr bool kVerbose = false;
  static constexpr bool kCollectStats = false;
  static constexpr bool kEviction = true;
  static constexpr size_t kBucketSize = 15;
  typedef ::mica::pool::CircularLog<MrvCircularLogConfig> Pool;
  typedef MemfdShmAlloc Alloc;
};

struct MrvPartitionsConfig : public ::mica::processor::BasicPartitionsConfig {
  static constexpr size_t kMaxLCoreCount = 64;
  static constexpr size_t kMaxPartitionCount = 256;
  static constexpr bool kPrefetchTable = true;
  static constexpr bool kPrefetchPool = true;
  /* Matches crossroadsfpga/enso_eval/mica2/src/mica/test/server.cc:9 */
  static constexpr bool kSkipPrefetchingForRecentKeyHashes = false;
  static constexpr bool kAutoStageGap = false;
  static constexpr bool kVerbose = false;
  typedef ::mica::table::LTable<MrvLTableConfig> Table;
  typedef MemfdShmAlloc Alloc;
};

typedef ::mica::processor::Partitions<MrvPartitionsConfig> MrvProcessor;

class BatchRequestAccessor : public ::mica::processor::RequestAccessorInterface {
 public:
  BatchRequestAccessor(mrv281_mica2_req_t* reqs, size_t count,
                       mrv281_mica2_batch_stats_t* st)
      : reqs_(reqs), count_(count), st_(st) {}

  bool prepare(size_t index) { return index < count_; }

  ::mica::processor::Operation get_operation(size_t index) {
    return reqs_[index].op == MRV281_MICA_OP_GET
               ? ::mica::processor::Operation::kGet
               : ::mica::processor::Operation::kSet;
  }

  uint64_t get_key_hash(size_t index) { return reqs_[index].key_hash; }

  const char* get_key(size_t index) {
    return reinterpret_cast<const char*>(reqs_[index].key);
  }

  size_t get_key_length(size_t index) { return reqs_[index].key_len; }

  const char* get_value(size_t index) {
    return reinterpret_cast<const char*>(reqs_[index].val);
  }

  size_t get_value_length(size_t index) { return reqs_[index].val_len; }

  char* get_out_value(size_t index) {
    return reinterpret_cast<char*>(reqs_[index].val);
  }

  size_t get_out_value_length(size_t index) {
    (void)index;
    return MRV281_MICA_MAX_VAL;
  }

  void set_out_value_length(size_t index, size_t len) {
    reqs_[index].val_len = static_cast<uint8_t>(len);
  }

  void set_result(size_t index, ::mica::table::Result result) {
    reqs_[index].result = static_cast<uint8_t>(result);
    if (st_ != nullptr) {
      if (result == ::mica::table::Result::kRejected) {
        st_->rejected++;
      } else if (reqs_[index].op == MRV281_MICA_OP_GET) {
        if (result == ::mica::table::Result::kSuccess) {
          st_->get_hits++;
        } else {
          st_->get_misses++;
        }
      } else {
        if (result == ::mica::table::Result::kSuccess) {
          st_->set_ok++;
        } else {
          st_->set_err++;
        }
      }
    }
  }

  void retire(size_t index) { (void)index; }

 private:
  mrv281_mica2_req_t* reqs_;
  size_t count_;
  mrv281_mica2_batch_stats_t* st_;
};

class ZcBatchRequestAccessor : public ::mica::processor::RequestAccessorInterface {
 public:
  ZcBatchRequestAccessor(mrv281_mica2_zc_req_t* reqs, size_t count,
                         mrv281_mica2_batch_stats_t* st)
      : reqs_(reqs), count_(count), st_(st) {}

  bool prepare(size_t index) { return index < count_; }

  ::mica::processor::Operation get_operation(size_t index) {
    return reqs_[index].op == MRV281_MICA_OP_GET
               ? ::mica::processor::Operation::kGet
               : ::mica::processor::Operation::kSet;
  }

  uint64_t get_key_hash(size_t index) { return reqs_[index].key_hash; }

  const char* get_key(size_t index) {
    return reinterpret_cast<const char*>(reqs_[index].key);
  }

  size_t get_key_length(size_t index) { return reqs_[index].key_len; }

  const char* get_value(size_t index) {
    return reinterpret_cast<const char*>(reqs_[index].val);
  }

  size_t get_value_length(size_t index) { return reqs_[index].val_len; }

  char* get_out_value(size_t index) {
    return reinterpret_cast<char*>(reqs_[index].out_val);
  }

  size_t get_out_value_length(size_t index) {
    return reqs_[index].out_cap;
  }

  void set_out_value_length(size_t index, size_t len) {
    reqs_[index].val_len = static_cast<uint8_t>(len);
  }

  void set_result(size_t index, ::mica::table::Result result) {
    reqs_[index].result = static_cast<uint8_t>(result);
    if (st_ != nullptr) {
      if (result == ::mica::table::Result::kRejected) {
        st_->rejected++;
      } else if (reqs_[index].op == MRV281_MICA_OP_GET) {
        if (result == ::mica::table::Result::kSuccess) {
          st_->get_hits++;
        } else {
          st_->get_misses++;
        }
      } else {
        if (result == ::mica::table::Result::kSuccess) {
          st_->set_ok++;
        } else {
          st_->set_err++;
        }
      }
    }
  }

  void retire(size_t index) { (void)index; }

 private:
  mrv281_mica2_zc_req_t* reqs_;
  size_t count_;
  mrv281_mica2_batch_stats_t* st_;
};
}  // namespace

struct mrv281_mica2_ctx {
  MemfdShmAlloc* alloc;
  MrvProcessor* proc;
  std::vector<uint16_t> lcores;
  uint16_t lcore_to_worker[MrvPartitionsConfig::kMaxLCoreCount];
};

extern "C" {

uint64_t mrv281_mica2_cityhash64(const uint8_t* key, size_t key_len) {
  return ::mica::util::hash(key, key_len);
}

mrv281_mica2_ctx_t* mrv281_mica2_create(
    const uint16_t* lcores,
    size_t n_lcores,
    uint16_t partition_count,
    uint64_t total_size_bytes,
    uint64_t total_item_count,
    uint8_t stage_gap,
    int use_hugetlb) {
  if (lcores == nullptr || n_lcores == 0 || partition_count == 0) {
    return nullptr;
  }

  auto* ctx = new mrv281_mica2_ctx();
  for (size_t i = 0; i < MrvPartitionsConfig::kMaxLCoreCount; ++i) {
    ctx->lcore_to_worker[i] = 0;
  }

  auto cfg = ::mica::util::Config::empty_dict("mrv281_processor");
  auto lc_arr = ::mica::util::Config::empty_array("lcores");
  for (size_t i = 0; i < n_lcores; ++i) {
    uint16_t lc = lcores[i];
    if (lc >= MrvPartitionsConfig::kMaxLCoreCount) {
      std::fprintf(stderr,
                   "mrv281_mica2_create: lcore %u >= kMaxLCoreCount (%zu)\n",
                   lc, MrvPartitionsConfig::kMaxLCoreCount);
      delete ctx;
      return nullptr;
    }
    lc_arr.push_back_uint64(lc);
    ctx->lcores.push_back(lc);
    ctx->lcore_to_worker[lc] = static_cast<uint16_t>(i);
  }

  cfg.insert_array("lcores", lc_arr);
  cfg.insert_uint64("partition_count", partition_count);
  cfg.insert_uint64("total_size", total_size_bytes);
  cfg.insert_uint64("total_item_count", total_item_count);
  /* Strict EREW per-core partitioning matching Ensō §7.3.3 config_server.py:34-35 */
  cfg.insert_bool("concurrent_read", false);
  cfg.insert_bool("concurrent_write", false);
  cfg.insert_double("mth_threshold", 0.5);
  cfg.insert_uint64("stage_gap", stage_gap);

  ctx->alloc = new MemfdShmAlloc(use_hugetlb != 0);
  ctx->proc = new MrvProcessor(cfg, ctx->alloc);
  return ctx;
}

void mrv281_mica2_destroy(mrv281_mica2_ctx_t* ctx) {
  if (ctx == nullptr) return;
  delete ctx->proc;
  delete ctx->alloc;
  delete ctx;
}

void mrv281_mica2_bind_thread(uint16_t lcore_id) {
  ::mica::util::lcore.pin_thread(lcore_id);
}

uint16_t mrv281_mica2_partition_id(const mrv281_mica2_ctx_t* ctx,
                                   uint64_t key_hash) {
  return ctx->proc->get_partition_id(key_hash);
}

uint16_t mrv281_mica2_owner_worker(const mrv281_mica2_ctx_t* ctx,
                                   uint64_t key_hash) {
  uint16_t pid = ctx->proc->get_partition_id(key_hash);
  uint16_t owner_lc = ctx->proc->get_owner_lcore_id(pid);
  return ctx->lcore_to_worker[owner_lc];
}

uint8_t mrv281_mica2_populate_one(
    mrv281_mica2_ctx_t* ctx,
    uint64_t key_hash,
    const uint8_t* key,
    size_t key_len,
    const uint8_t* val,
    size_t val_len) {
  uint16_t pid = ctx->proc->get_partition_id(key_hash);
  auto* tbl = ctx->proc->get_table(pid);
  /* Upstream memcpy<8>/memcmp_equal<8> requires 8-byte aligned buffers & lengths */
  alignas(8) uint8_t kbuf[MRV281_MICA_MAX_KEY] = {0};
  alignas(8) uint8_t vbuf[MRV281_MICA_MAX_VAL] = {0};
  std::memcpy(kbuf, key, key_len);
  std::memcpy(vbuf, val, val_len);
  auto res = tbl->set(key_hash, reinterpret_cast<const char*>(kbuf), key_len,
                      reinterpret_cast<const char*>(vbuf), val_len, true);
  return static_cast<uint8_t>(res);
}

int mrv281_mica2_verify_one(
    const mrv281_mica2_ctx_t* ctx,
    uint64_t key_hash,
    const uint8_t* key,
    size_t key_len,
    const uint8_t* expected_val,
    size_t val_len) {
  uint16_t pid = ctx->proc->get_partition_id(key_hash);
  const auto* tbl = ctx->proc->get_table(pid);
  alignas(8) uint8_t kbuf[MRV281_MICA_MAX_KEY] = {0};
  alignas(8) uint8_t out_val[MRV281_MICA_MAX_VAL] = {0};
  std::memcpy(kbuf, key, key_len);
  size_t out_len = 0;
  auto res = tbl->get(key_hash, reinterpret_cast<const char*>(kbuf), key_len,
                      reinterpret_cast<char*>(out_val), sizeof(out_val),
                      &out_len, false);
  if (res != ::mica::table::Result::kSuccess || out_len != val_len) {
    return 0;
  }
  return std::memcmp(out_val, expected_val, val_len) == 0 ? 1 : 0;
}

void mrv281_mica2_process_batch(
    mrv281_mica2_ctx_t* ctx,
    mrv281_mica2_req_t* reqs,
    size_t n_reqs,
    mrv281_mica2_batch_stats_t* st) {
  if (n_reqs == 0) return;
  BatchRequestAccessor ra(reqs, n_reqs, st);
  ctx->proc->process(ra);
}
void mrv281_mica2_process_batch_zc(
    mrv281_mica2_ctx_t* ctx,
    mrv281_mica2_zc_req_t* reqs,
    size_t n_reqs,
    mrv281_mica2_batch_stats_t* st) {
  if (n_reqs == 0) return;
  ZcBatchRequestAccessor ra(reqs, n_reqs, st);
  ctx->proc->process(ra);
}

uint64_t mrv281_mica2_mem_bytes(const mrv281_mica2_ctx_t* ctx) {
  return ctx != nullptr && ctx->alloc != nullptr ? ctx->alloc->get_memuse() : 0;
}

int mrv281_mica2_used_hugetlb(const mrv281_mica2_ctx_t* ctx) {
  return ctx != nullptr && ctx->alloc != nullptr && ctx->alloc->used_hugetlb()
             ? 1
             : 0;
}

}  // extern "C"
