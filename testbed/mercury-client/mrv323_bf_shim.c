/* Minimal libibverbs + libmlx5 (mlx5dv) shim for MRV-323 mercury real-hardware
 * BlueFlame (fenced / unfenced / MOVDIR64B) & MEMIC BAR0 WC benchmarks.
 *
 * Build on mercury:
 *   gcc -O2 -Wall -Wextra -Werror -c mrv323_bf_shim.c -o /tmp/mrv323_bf_shim.o
 */
#define _GNU_SOURCE
#include <endian.h>
#include <errno.h>
#include <infiniband/mlx5dv.h>
#include <infiniband/verbs.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define BF_RING_SLOTS 1024
#define BF_RING_MASK  (BF_RING_SLOTS - 1)
#define BF_CELL_BYTES 64

struct mrv323_bf_chan {
    struct ibv_context *ctx;
    struct ibv_pd *pd;
    struct ibv_cq *cq1;
    struct ibv_cq *cq2;
    struct ibv_qp *qp1;
    struct ibv_qp *qp2;
    struct ibv_mr *mr;
    uint8_t *rx_ring;       /* 1024 * 64B host DMA target ring */
    uint8_t *tx_scratch;    /* 64B scratch for ibv_post_send inline */
    void *sq_buf;
    __be32 *sq_dbrec;
    uint32_t sq_wqe_cnt;
    void *bf_reg;
    uint32_t bf_size;
    uint32_t bf_off;
    uint32_t qpn;
    uint32_t rkey;
    uint32_t lkey;
    uint16_t pi;
};

static inline void sfence_bar(void) {
    __asm__ __volatile__("sfence" ::: "memory");
}

static inline void movdir64b_inst(void *dst, const void *src) {
    __asm__ __volatile__(".byte 0x66, 0x0f, 0x38, 0xf8, 0x02"
                         :
                         : "a"(dst), "d"(src)
                         : "memory");
}

static inline void copy64_wc(void *dst, const void *src) {
    const uint64_t *s = (const uint64_t *)src;
    volatile uint64_t *d = (volatile uint64_t *)dst;
    d[0] = s[0];
    d[1] = s[1];
    d[2] = s[2];
    d[3] = s[3];
    d[4] = s[4];
    d[5] = s[5];
    d[6] = s[6];
    d[7] = s[7];
}

struct mrv323_bf_chan *mrv323_bf_open(const char *dev_name, int gid_idx) {
    int n = 0;
    struct ibv_device **list = ibv_get_device_list(&n);
    if (!list) return NULL;
    struct ibv_device *dev = NULL;
    for (int i = 0; i < n; i++) {
        if (strcmp(ibv_get_device_name(list[i]), dev_name) == 0) {
            dev = list[i];
            break;
        }
    }
    if (!dev) {
        ibv_free_device_list(list);
        return NULL;
    }
    struct ibv_context *ctx = ibv_open_device(dev);
    ibv_free_device_list(list);
    if (!ctx) return NULL;

    struct ibv_pd *pd = ibv_alloc_pd(ctx);
    struct ibv_cq *cq1 = pd ? ibv_create_cq(ctx, 4096, NULL, NULL, 0) : NULL;
    struct ibv_cq *cq2 = pd ? ibv_create_cq(ctx, 256, NULL, NULL, 0) : NULL;
    if (!pd || !cq1 || !cq2) goto fail_ctx;

    struct ibv_qp_init_attr qia;
    memset(&qia, 0, sizeof(qia));
    qia.send_cq = cq1;
    qia.recv_cq = cq1;
    qia.qp_type = IBV_QPT_RC;
    qia.cap.max_send_wr = 1024;
    qia.cap.max_recv_wr = 64;
    qia.cap.max_send_sge = 1;
    qia.cap.max_recv_sge = 1;
    qia.cap.max_inline_data = 256;
    struct ibv_qp *qp1 = ibv_create_qp(pd, &qia);
    qia.send_cq = cq2;
    qia.recv_cq = cq2;
    struct ibv_qp *qp2 = ibv_create_qp(pd, &qia);
    if (!qp1 || !qp2) goto fail_qp;

    struct ibv_qp_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.qp_state = IBV_QPS_INIT;
    attr.pkey_index = 0;
    attr.port_num = 1;
    attr.qp_access_flags = IBV_ACCESS_LOCAL_WRITE | IBV_ACCESS_REMOTE_WRITE;
    int flags = IBV_QP_STATE | IBV_QP_PKEY_INDEX | IBV_QP_PORT | IBV_QP_ACCESS_FLAGS;
    if (ibv_modify_qp(qp1, &attr, flags) || ibv_modify_qp(qp2, &attr, flags))
        goto fail_qp;

    union ibv_gid gid;
    if (ibv_query_gid(ctx, 1, gid_idx, &gid) != 0) goto fail_qp;

    struct ibv_qp *qps[2] = {qp1, qp2};
    uint32_t dq[2] = {qp2->qp_num, qp1->qp_num};
    for (int i = 0; i < 2; i++) {
        memset(&attr, 0, sizeof(attr));
        attr.qp_state = IBV_QPS_RTR;
        attr.path_mtu = IBV_MTU_1024;
        attr.dest_qp_num = dq[i];
        attr.rq_psn = 0;
        attr.max_dest_rd_atomic = 1;
        attr.min_rnr_timer = 12;
        attr.ah_attr.is_global = 1;
        attr.ah_attr.port_num = 1;
        attr.ah_attr.grh.dgid = gid;
        attr.ah_attr.grh.sgid_index = gid_idx;
        attr.ah_attr.grh.hop_limit = 64;
        if (ibv_modify_qp(qps[i], &attr,
                          IBV_QP_STATE | IBV_QP_AV | IBV_QP_PATH_MTU |
                              IBV_QP_DEST_QPN | IBV_QP_RQ_PSN |
                              IBV_QP_MAX_DEST_RD_ATOMIC | IBV_QP_MIN_RNR_TIMER))
            goto fail_qp;

        memset(&attr, 0, sizeof(attr));
        attr.qp_state = IBV_QPS_RTS;
        attr.timeout = 14;
        attr.retry_cnt = 7;
        attr.rnr_retry = 7;
        attr.sq_psn = 0;
        attr.max_rd_atomic = 1;
        if (ibv_modify_qp(qps[i], &attr,
                          IBV_QP_STATE | IBV_QP_TIMEOUT | IBV_QP_RETRY_CNT |
                              IBV_QP_RNR_RETRY | IBV_QP_SQ_PSN |
                              IBV_QP_MAX_QP_RD_ATOMIC))
            goto fail_qp;
    }

    struct mlx5dv_qp dv_qp;
    struct mlx5dv_obj dv_obj;
    memset(&dv_qp, 0, sizeof(dv_qp));
    memset(&dv_obj, 0, sizeof(dv_obj));
    dv_obj.qp.in = qp1;
    dv_obj.qp.out = &dv_qp;
    if (mlx5dv_init_obj(&dv_obj, MLX5DV_OBJ_QP) != 0 || !dv_qp.bf.reg || dv_qp.bf.size == 0)
        goto fail_qp;

    size_t ring_bytes = BF_RING_SLOTS * BF_CELL_BYTES;
    uint8_t *rx_ring = aligned_alloc(4096, ring_bytes + 4096);
    if (!rx_ring) goto fail_qp;
    memset(rx_ring, 0, ring_bytes + 4096);
    struct ibv_mr *mr = ibv_reg_mr(pd, rx_ring, ring_bytes + 4096,
                                   IBV_ACCESS_LOCAL_WRITE | IBV_ACCESS_REMOTE_WRITE);
    if (!mr) {
        free(rx_ring);
        goto fail_qp;
    }

    struct mrv323_bf_chan *ch = calloc(1, sizeof(*ch));
    if (!ch) {
        ibv_dereg_mr(mr);
        free(rx_ring);
        goto fail_qp;
    }
    ch->ctx = ctx;
    ch->pd = pd;
    ch->cq1 = cq1;
    ch->cq2 = cq2;
    ch->qp1 = qp1;
    ch->qp2 = qp2;
    ch->mr = mr;
    ch->rx_ring = rx_ring;
    ch->tx_scratch = rx_ring + ring_bytes;
    ch->sq_buf = dv_qp.sq.buf;
    ch->sq_dbrec = dv_qp.dbrec;
    ch->sq_wqe_cnt = dv_qp.sq.wqe_cnt;
    ch->bf_reg = dv_qp.bf.reg;
    ch->bf_size = dv_qp.bf.size;
    ch->bf_off = 0;
    ch->qpn = qp1->qp_num;
    ch->rkey = mr->rkey;
    ch->lkey = mr->lkey;
    ch->pi = 0;
    return ch;

fail_qp:
    if (qp1) ibv_destroy_qp(qp1);
    if (qp2) ibv_destroy_qp(qp2);
fail_ctx:
    if (cq1) ibv_destroy_cq(cq1);
    if (cq2) ibv_destroy_cq(cq2);
    if (pd) ibv_dealloc_pd(pd);
    ibv_close_device(ctx);
    return NULL;
}

uint8_t *mrv323_bf_rx_ring(const struct mrv323_bf_chan *ch) {
    return ch ? ch->rx_ring : NULL;
}

uint32_t mrv323_bf_size(const struct mrv323_bf_chan *ch) {
    return ch ? ch->bf_size : 0;
}

/* Post one 64B inline RDMA WRITE WQE (24B payload: seq, tsc, tag) to rx_ring[slot].
 * mode:
 *   0 = bf_ibv      (stock libmlx5 ibv_post_send IBV_SEND_INLINE)
 *   1 = bf_fenced   (direct mlx5dv bf.reg WC + SFENCE per WQE)
 *   2 = bf_unfenced (direct mlx5dv bf.reg WC, SFENCE only when do_fence != 0)
 *   3 = bf_movdir64b(direct mlx5dv bf.reg MOVDIR64B, SFENCE only when do_fence != 0)
 */
int mrv323_bf_post(struct mrv323_bf_chan *ch, uint32_t slot, uint64_t seq,
                   uint64_t tsc, uint64_t tag, int mode, int signaled,
                   int do_fence) {
    uintptr_t dst_addr = (uintptr_t)(ch->rx_ring + ((slot & BF_RING_MASK) * BF_CELL_BYTES));
    if (mode == 0) {
        uint64_t *p = (uint64_t *)ch->tx_scratch;
        p[0] = seq;
        p[1] = tsc;
        p[2] = tag;
        struct ibv_sge sge = {
            .addr = (uintptr_t)ch->tx_scratch,
            .length = 24,
            .lkey = ch->lkey,
        };
        struct ibv_send_wr wr;
        struct ibv_send_wr *bad = NULL;
        memset(&wr, 0, sizeof(wr));
        wr.wr_id = seq;
        wr.sg_list = &sge;
        wr.num_sge = 1;
        wr.opcode = IBV_WR_RDMA_WRITE;
        wr.send_flags = IBV_SEND_INLINE | (signaled ? IBV_SEND_SIGNALED : 0);
        wr.wr.rdma.remote_addr = dst_addr;
        wr.wr.rdma.rkey = ch->rkey;
        return ibv_post_send(ch->qp1, &wr, &bad);
    }

    uint8_t wqe[64] __attribute__((aligned(64)));
    memset(wqe, 0, sizeof(wqe));
    struct mlx5_wqe_ctrl_seg *ctrl = (struct mlx5_wqe_ctrl_seg *)wqe;
    struct mlx5_wqe_raddr_seg *raddr = (struct mlx5_wqe_raddr_seg *)(wqe + 16);
    struct mlx5_wqe_inl_data_seg *inl = (struct mlx5_wqe_inl_data_seg *)(wqe + 32);
    uint64_t *pay = (uint64_t *)(wqe + 36);

    uint8_t fm = signaled ? MLX5_WQE_CTRL_CQ_UPDATE : 0;
    mlx5dv_set_ctrl_seg(ctrl, ch->pi, MLX5_OPCODE_RDMA_WRITE, 0, ch->qpn, fm, 4, 0, 0);
    raddr->raddr = htobe64(dst_addr);
    raddr->rkey = htobe32(ch->rkey);
    raddr->reserved = 0;
    inl->byte_count = htobe32(24u | MLX5_INLINE_SEG);
    pay[0] = seq;
    pay[1] = tsc;
    pay[2] = tag;

    uint32_t idx = ch->pi & (ch->sq_wqe_cnt - 1);
    memcpy((uint8_t *)ch->sq_buf + (idx * 64u), wqe, 64);
    ch->pi++;
    *ch->sq_dbrec = htobe32((uint32_t)ch->pi);

    void *bf_dst = (uint8_t *)ch->bf_reg + ch->bf_off;
    ch->bf_off ^= ch->bf_size;

    if (mode == 1) {
        copy64_wc(bf_dst, wqe);
        sfence_bar();
    } else if (mode == 2) {
        copy64_wc(bf_dst, wqe);
        if (do_fence) sfence_bar();
    } else {
        movdir64b_inst(bf_dst, wqe);
        if (do_fence) sfence_bar();
    }
    return 0;
}

void mrv323_bf_flush(void) {
    sfence_bar();
}

/* Poll up to max_n CQEs; returns completed count (>=0) and adds non-SUCCESS count to *errs. */
int mrv323_bf_poll_cq(struct mrv323_bf_chan *ch, int max_n, uint64_t *errs) {
    struct ibv_wc wcs[64];
    if (max_n > 64) max_n = 64;
    int c = ibv_poll_cq(ch->cq1, max_n, wcs);
    if (c < 0) return c;
    for (int i = 0; i < c; i++) {
        if (wcs[i].status != IBV_WC_SUCCESS) {
            (*errs)++;
        }
    }
    return c;
}

void mrv323_bf_close(struct mrv323_bf_chan *ch) {
    if (!ch) return;
    ibv_dereg_mr(ch->mr);
    ibv_destroy_qp(ch->qp1);
    ibv_destroy_qp(ch->qp2);
    ibv_destroy_cq(ch->cq1);
    ibv_destroy_cq(ch->cq2);
    ibv_dealloc_pd(ch->pd);
    ibv_close_device(ch->ctx);
    free(ch->rx_ring);
    free(ch);
}

/* ---- On-chip MEMIC BAR0 WC window (same as MRV-300) ---- */

struct mrv323_dm_handle {
    struct ibv_context *ctx;
    struct ibv_dm *dm;
    void *va;
    size_t len;
};

static void *find_uverbs_mmap(size_t len) {
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f) return NULL;
    char line[512];
    void *found = NULL;
    while (fgets(line, sizeof(line), f)) {
        if (!strstr(line, "uverbs")) continue;
        unsigned long s = 0, e = 0;
        if (sscanf(line, "%lx-%lx", &s, &e) == 2 && (e - s) == len) {
            found = (void *)s;
        }
    }
    fclose(f);
    return found;
}

struct mrv323_dm_handle *mrv323_dm_open(const char *dev_name, size_t max_len) {
    int n = 0;
    struct ibv_device **list = ibv_get_device_list(&n);
    if (!list) return NULL;
    struct ibv_device *dev = NULL;
    for (int i = 0; i < n; i++) {
        if (strcmp(ibv_get_device_name(list[i]), dev_name) == 0) {
            dev = list[i];
            break;
        }
    }
    if (!dev) {
        ibv_free_device_list(list);
        return NULL;
    }
    struct ibv_context *ctx = ibv_open_device(dev);
    ibv_free_device_list(list);
    if (!ctx) return NULL;

    struct ibv_device_attr_ex attr;
    memset(&attr, 0, sizeof(attr));
    if (ibv_query_device_ex(ctx, NULL, &attr) != 0 || attr.max_dm_size == 0) {
        ibv_close_device(ctx);
        return NULL;
    }
    size_t len = (size_t)attr.max_dm_size;
    if (max_len > 0 && len > max_len) len = max_len;

    struct ibv_alloc_dm_attr da;
    memset(&da, 0, sizeof(da));
    da.length = len;
    struct ibv_dm *dm = ibv_alloc_dm(ctx, &da);
    if (!dm) {
        ibv_close_device(ctx);
        return NULL;
    }
    void *va = find_uverbs_mmap(len);
    if (!va) {
        ibv_free_dm(dm);
        ibv_close_device(ctx);
        return NULL;
    }
    struct mrv323_dm_handle *h = calloc(1, sizeof(*h));
    if (!h) {
        ibv_free_dm(dm);
        ibv_close_device(ctx);
        return NULL;
    }
    h->ctx = ctx;
    h->dm = dm;
    h->va = va;
    h->len = len;
    return h;
}

void *mrv323_dm_va(const struct mrv323_dm_handle *h) {
    return h ? h->va : NULL;
}

size_t mrv323_dm_len(const struct mrv323_dm_handle *h) {
    return h ? h->len : 0;
}

void mrv323_dm_close(struct mrv323_dm_handle *h) {
    if (!h) return;
    ibv_free_dm(h->dm);
    ibv_close_device(h->ctx);
    free(h);
}
