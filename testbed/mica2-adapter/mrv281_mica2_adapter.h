#ifndef MRV281_MICA2_ADAPTER_H
#define MRV281_MICA2_ADAPTER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MRV281_MICA_OP_GET 1
#define MRV281_MICA_OP_SET 2

/* Matches upstream ::mica::table::Result enum values */
#define MRV281_MICA_RES_SUCCESS 0
#define MRV281_MICA_RES_NOT_FOUND 4
#define MRV281_MICA_RES_REJECTED 5

#define MRV281_MICA_MAX_KEY 32
#define MRV281_MICA_MAX_VAL 128

typedef struct mrv281_mica2_ctx mrv281_mica2_ctx_t;

typedef struct {
    uint8_t op;         /* MRV281_MICA_OP_GET or MRV281_MICA_OP_SET */
    uint8_t result;     /* out: ::mica::table::Result */
    uint8_t key_len;    /* in: 8 (tiny) or 16 (small) */
    uint8_t val_len;    /* in (SET): 8 or 64; out (GET): actual val len */
    uint32_t reserved;
    uint64_t key_hash;  /* in: CityHash64(key, key_len) */
    uint8_t key[MRV281_MICA_MAX_KEY]; /* in: 8-byte aligned */
    uint8_t val[MRV281_MICA_MAX_VAL]; /* in (SET) / out (GET): 8-byte aligned */
} __attribute__((aligned(64))) mrv281_mica2_req_t;

typedef struct {
    uint64_t get_hits;
    uint64_t get_misses;
    uint64_t set_ok;
    uint64_t set_err;
    uint64_t rejected;
} mrv281_mica2_batch_stats_t;

/* Exact upstream ::mica::util::hash (CityHash64) */
uint64_t mrv281_mica2_cityhash64(const uint8_t* key, size_t key_len);

/* Create unmodified upstream MICA2 Partitions<LTable<CircularLog>> instance. */
mrv281_mica2_ctx_t* mrv281_mica2_create(
    const uint16_t* lcores,
    size_t n_lcores,
    uint16_t partition_count,
    uint64_t total_size_bytes,
    uint64_t total_item_count,
    uint8_t stage_gap,
    int use_hugetlb);

void mrv281_mica2_destroy(mrv281_mica2_ctx_t* ctx);

/* Bind calling thread to Linux CPU and set upstream ::mica::util::lcore TLS ID. */
void mrv281_mica2_bind_thread(uint16_t lcore_id);

/* Upstream Partitions::get_partition_id(key_hash) and owning worker index [0..n_lcores). */
uint16_t mrv281_mica2_partition_id(const mrv281_mica2_ctx_t* ctx, uint64_t key_hash);
uint16_t mrv281_mica2_owner_worker(const mrv281_mica2_ctx_t* ctx, uint64_t key_hash);

/* Pre-populate one key directly into its owning partition's upstream LTable (init only). */
uint8_t mrv281_mica2_populate_one(
    mrv281_mica2_ctx_t* ctx,
    uint64_t key_hash,
    const uint8_t* key,
    size_t key_len,
    const uint8_t* val,
    size_t val_len);

/* Verify one key exists and matches expected value byte-for-byte (init audit). */
int mrv281_mica2_verify_one(
    const mrv281_mica2_ctx_t* ctx,
    uint64_t key_hash,
    const uint8_t* key,
    size_t key_len,
    const uint8_t* expected_val,
    size_t val_len);

/* Execute a batch of 1..=32 requests through UNMODIFIED UPSTREAM Partitions::process(ra). */
void mrv281_mica2_process_batch(
    mrv281_mica2_ctx_t* ctx,
    mrv281_mica2_req_t* reqs,
    size_t n_reqs,
    mrv281_mica2_batch_stats_t* st);

/* Zero-copy batch request descriptor (MRV-291): points directly to 8-byte-aligned
 * key/in_val bytes in RX ring (or mbuf) and writes GET values directly into the
 * 8-byte-aligned TX staging buffer (Aligned64/Aligned128 or mbuf). */
typedef struct {
    uint8_t op;          /* MRV281_MICA_OP_GET or MRV281_MICA_OP_SET */
    uint8_t result;      /* out: ::mica::table::Result */
    uint8_t key_len;     /* in: 8 (tiny) or 16 (small) */
    uint8_t val_len;     /* in (SET): 8 or 64; out (GET): actual val len */
    uint32_t out_cap;    /* in: capacity of out_val buffer (>= 8 or 64) */
    uint64_t key_hash;   /* in: CityHash64(key, key_len) */
    const uint8_t* key;  /* in: 8-byte aligned key bytes */
    const uint8_t* val;  /* in (SET): 8-byte aligned value bytes */
    uint8_t* out_val;    /* out (GET): 8-byte aligned output value buffer */
} mrv281_mica2_zc_req_t;

/* Execute a zero-copy batch through UNMODIFIED UPSTREAM Partitions::process(ra). */
void mrv281_mica2_process_batch_zc(
    mrv281_mica2_ctx_t* ctx,
    mrv281_mica2_zc_req_t* reqs,
    size_t n_reqs,
    mrv281_mica2_batch_stats_t* st);
/* Memory and hugepage reporting for telemetry / audit. */
uint64_t mrv281_mica2_mem_bytes(const mrv281_mica2_ctx_t* ctx);
int mrv281_mica2_used_hugetlb(const mrv281_mica2_ctx_t* ctx);

#ifdef __cplusplus
}
#endif

#endif /* MRV281_MICA2_ADAPTER_H */
