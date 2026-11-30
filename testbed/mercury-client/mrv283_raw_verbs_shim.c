/* Thin C FFI shim around libibverbs IBV_QPT_RAW_PACKET + ibv_create_flow (ETH src_mac steering)
 * + optional mlx5dv Direct Verbs hardware RX CQE compression (8 mini-CQEs per 64 B PCIe write!)
 * for MRV-283 on mercury (mlx5_2, CAP_NET_RAW only; NO hugepages, NO kernel driver unbind).
 */
#define _DEFAULT_SOURCE
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <errno.h>
#include <endian.h>
#include <arpa/inet.h>
#include <infiniband/verbs.h>
#include <infiniband/mlx5dv.h>

#define MLX5_CQE_COMPRESSED_FMT 0x3u
#define MLX5_CQE_INVALIDATE_VAL ((uint8_t)(MLX5_CQE_INVALID << 4))

struct raw_mini_cqe8 {
    uint32_t rx_hash_result;
    uint32_t byte_cnt; /* big-endian */
};

typedef struct {
    struct ibv_context *ctx;
    struct ibv_pd *pd;
    struct ibv_cq *send_cq;
    struct ibv_cq *recv_cq;
    struct ibv_cq_ex *recv_cq_ex;
    struct ibv_qp *qp;
    struct ibv_flow *flow;
    struct ibv_mr *rx_mr;
    struct ibv_mr *tx_mr;
    uint8_t *rx_buf;
    uint8_t *tx_buf;
    uint32_t max_inline_data;
    uint32_t rx_slots;
    uint32_t rx_stride;
    uint32_t tx_slots;
    uint32_t tx_stride;
    uint64_t unsignaled_cnt;
    uint32_t cqe_compress_active;

    /* Direct Verbs compressed RX CQ + RQ state (active when cqe_compress_active == 1) */
    uint8_t *dv_cq_buf;
    volatile uint32_t *dv_cq_dbrec;
    uint32_t dv_cqe_cnt;
    uint32_t dv_cqe_mask;
    uint32_t dv_cqe_size;
    uint32_t dv_cq_ci;

    uint8_t *dv_rq_buf;
    volatile uint32_t *dv_rq_dbrec;
    uint32_t dv_rq_wqe_cnt;
    uint32_t dv_rq_mask;
    uint32_t dv_rq_stride;
    uint32_t dv_rq_pi;
    uint32_t *dv_rq_wr_ids;

    /* Mini-CQE decompression cursor (mirrors DPDK mlx5_rx.c rxq_zip) */
    uint32_t zip_ai;
    uint32_t zip_ca;
    uint32_t zip_na;
    uint32_t zip_cqe_cnt;
    uint32_t zip_cq_ci;
    uint16_t zip_wqe_idx;
} RawClient;

struct raw_eth_flow {
    struct ibv_flow_attr attr;
    struct ibv_flow_spec_eth eth;
};
_Static_assert(sizeof(struct raw_eth_flow) == sizeof(struct ibv_flow_attr) + sizeof(struct ibv_flow_spec_eth),
               "raw_eth_flow must have no inter-member padding");

static inline volatile struct mlx5_cqe64 *dv_cqe_at(const RawClient *r, uint32_t ci) {
    uint32_t idx = ci & r->dv_cqe_mask;
    uint8_t *p = r->dv_cq_buf + (size_t)idx * r->dv_cqe_size + (r->dv_cqe_size - 64u);
    return (volatile struct mlx5_cqe64 *)p;
}

static inline void dv_post_rq_one(RawClient *r, uint32_t slot) {
    uint32_t idx = r->dv_rq_pi & r->dv_rq_mask;
    struct mlx5_wqe_data_seg *dseg =
        (struct mlx5_wqe_data_seg *)(r->dv_rq_buf + (size_t)idx * r->dv_rq_stride);
    dseg->byte_count = htonl(r->rx_stride);
    dseg->lkey = htonl(r->rx_mr->lkey);
    dseg->addr = htobe64((uint64_t)(uintptr_t)(r->rx_buf + (size_t)slot * r->rx_stride));
    r->dv_rq_wr_ids[idx] = slot;
    r->dv_rq_pi++;
}

RawClient *raw_open_ex(const char *dev_name, const uint8_t match_src_mac[6],
                       uint32_t rx_slots, uint32_t rx_stride,
                       uint32_t tx_slots, uint32_t tx_stride,
                       int cqe_compress) {
    int num = 0;
    struct ibv_device **devs = ibv_get_device_list(&num);
    if (!devs) {
        fprintf(stderr, "raw_open: ibv_get_device_list failed: %s\n", strerror(errno));
        return NULL;
    }
    struct ibv_device *chosen = NULL;
    for (int i = 0; i < num; i++) {
        if (strcmp(ibv_get_device_name(devs[i]), dev_name) == 0) {
            chosen = devs[i];
            break;
        }
    }
    if (!chosen) {
        fprintf(stderr, "raw_open: device %s not found\n", dev_name);
        ibv_free_device_list(devs);
        return NULL;
    }

    RawClient *r = (RawClient *)calloc(1, sizeof(RawClient));
    r->rx_slots = rx_slots;
    r->rx_stride = rx_stride;
    r->tx_slots = tx_slots;
    r->tx_stride = tx_stride;

    r->ctx = ibv_open_device(chosen);
    ibv_free_device_list(devs);
    if (!r->ctx) {
        fprintf(stderr, "raw_open: ibv_open_device failed: %s\n", strerror(errno));
        free(r);
        return NULL;
    }
    r->pd = ibv_alloc_pd(r->ctx);
    r->send_cq = ibv_create_cq(r->ctx, (int)tx_slots * 2, NULL, NULL, 0);

    if (cqe_compress) {
        struct mlx5dv_context dv_ctx;
        memset(&dv_ctx, 0, sizeof(dv_ctx));
        dv_ctx.comp_mask = MLX5DV_CONTEXT_MASK_CQE_COMPRESION;
        uint8_t fmt = MLX5DV_CQE_RES_FORMAT_HASH;
        if (mlx5dv_query_device(r->ctx, &dv_ctx) == 0 &&
            (dv_ctx.comp_mask & MLX5DV_CONTEXT_MASK_CQE_COMPRESION)) {
            if (dv_ctx.cqe_comp_caps.supported_format & MLX5DV_CQE_RES_FORMAT_HASH) {
                fmt = MLX5DV_CQE_RES_FORMAT_HASH;
            } else if (dv_ctx.cqe_comp_caps.supported_format & MLX5DV_CQE_RES_FORMAT_CSUM) {
                fmt = MLX5DV_CQE_RES_FORMAT_CSUM;
            }
        }
        struct ibv_cq_init_attr_ex cq_ex_attr;
        memset(&cq_ex_attr, 0, sizeof(cq_ex_attr));
        cq_ex_attr.cqe = (int)rx_slots * 2;
        cq_ex_attr.wc_flags = IBV_WC_EX_WITH_BYTE_LEN;
        cq_ex_attr.comp_mask = IBV_CQ_INIT_ATTR_MASK_FLAGS;
        cq_ex_attr.flags = IBV_CREATE_CQ_ATTR_SINGLE_THREADED;

        struct mlx5dv_cq_init_attr dv_cq_attr;
        memset(&dv_cq_attr, 0, sizeof(dv_cq_attr));
        dv_cq_attr.comp_mask = MLX5DV_CQ_INIT_ATTR_MASK_COMPRESSED_CQE | MLX5DV_CQ_INIT_ATTR_MASK_CQE_SIZE;
        dv_cq_attr.cqe_comp_res_format = fmt;
        dv_cq_attr.cqe_size = 64;

        struct ibv_cq_ex *cq_ex = mlx5dv_create_cq(r->ctx, &cq_ex_attr, &dv_cq_attr);
        if (cq_ex) {
            r->recv_cq_ex = cq_ex;
            r->recv_cq = ibv_cq_ex_to_cq(cq_ex);
            r->cqe_compress_active = 1;
        } else {
            fprintf(stderr, "raw_open_ex: mlx5dv_create_cq(compress fmt=%u) failed: %s, falling back\n",
                    (unsigned)fmt, strerror(errno));
            r->recv_cq = ibv_create_cq(r->ctx, (int)rx_slots * 2, NULL, NULL, 0);
            r->cqe_compress_active = 0;
        }
    } else {
        r->recv_cq = ibv_create_cq(r->ctx, (int)rx_slots * 2, NULL, NULL, 0);
        r->cqe_compress_active = 0;
    }

    if (!r->pd || !r->send_cq || !r->recv_cq) {
        fprintf(stderr, "raw_open: pd/cq creation failed: %s\n", strerror(errno));
        return NULL;
    }

    struct ibv_qp_init_attr qia;
    memset(&qia, 0, sizeof(qia));
    qia.send_cq = r->send_cq;
    qia.recv_cq = r->recv_cq;
    qia.qp_type = IBV_QPT_RAW_PACKET;
    qia.cap.max_send_wr = tx_slots;
    qia.cap.max_recv_wr = rx_slots;
    qia.cap.max_send_sge = 1;
    qia.cap.max_recv_sge = 1;
    qia.cap.max_inline_data = 128;
    qia.sq_sig_all = 0;
    r->qp = ibv_create_qp(r->pd, &qia);
    if (!r->qp) {
        fprintf(stderr, "raw_open: ibv_create_qp(IBV_QPT_RAW_PACKET) failed: %s (check cap_net_raw+ep!)\n",
                strerror(errno));
        return NULL;
    }
    r->max_inline_data = qia.cap.max_inline_data;

    struct ibv_qp_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.qp_state = IBV_QPS_INIT;
    attr.port_num = 1;
    if (ibv_modify_qp(r->qp, &attr, IBV_QP_STATE | IBV_QP_PORT)) {
        fprintf(stderr, "raw_open: modify INIT failed: %s\n", strerror(errno));
        return NULL;
    }
    memset(&attr, 0, sizeof(attr));
    attr.qp_state = IBV_QPS_RTR;
    if (ibv_modify_qp(r->qp, &attr, IBV_QP_STATE)) {
        fprintf(stderr, "raw_open: modify RTR failed: %s\n", strerror(errno));
        return NULL;
    }
    memset(&attr, 0, sizeof(attr));
    attr.qp_state = IBV_QPS_RTS;
    if (ibv_modify_qp(r->qp, &attr, IBV_QP_STATE)) {
        fprintf(stderr, "raw_open: modify RTS failed: %s\n", strerror(errno));
        return NULL;
    }

    struct raw_eth_flow fl;
    memset(&fl, 0, sizeof(fl));
    fl.attr.comp_mask = 0;
    fl.attr.type = IBV_FLOW_ATTR_NORMAL;
    fl.attr.size = sizeof(fl);
    fl.attr.priority = 0;
    fl.attr.num_of_specs = 1;
    fl.attr.port = 1;
    fl.attr.flags = 0;
    fl.eth.type = IBV_FLOW_SPEC_ETH;
    fl.eth.size = sizeof(struct ibv_flow_spec_eth);
    memcpy(fl.eth.val.src_mac, match_src_mac, 6);
    memset(fl.eth.mask.src_mac, 0xff, 6);
    fl.eth.val.ether_type = htons(0x0800);
    fl.eth.mask.ether_type = htons(0xffff);

    r->flow = ibv_create_flow(r->qp, &fl.attr);
    if (!r->flow) {
        fprintf(stderr, "raw_open: ibv_create_flow failed: %s\n", strerror(errno));
        return NULL;
    }

    size_t rx_bytes = (size_t)rx_slots * rx_stride;
    size_t tx_bytes = (size_t)tx_slots * tx_stride;
    if (posix_memalign((void **)&r->rx_buf, 4096, rx_bytes) != 0 ||
        posix_memalign((void **)&r->tx_buf, 4096, tx_bytes) != 0) {
        fprintf(stderr, "raw_open: posix_memalign failed\n");
        return NULL;
    }
    memset(r->rx_buf, 0, rx_bytes);
    memset(r->tx_buf, 0, tx_bytes);
    r->rx_mr = ibv_reg_mr(r->pd, r->rx_buf, rx_bytes, IBV_ACCESS_LOCAL_WRITE);
    r->tx_mr = ibv_reg_mr(r->pd, r->tx_buf, tx_bytes, IBV_ACCESS_LOCAL_WRITE);
    if (!r->rx_mr || !r->tx_mr) {
        fprintf(stderr, "raw_open: ibv_reg_mr failed: %s\n", strerror(errno));
        return NULL;
    }

    if (r->cqe_compress_active) {
        struct mlx5dv_cq dv_cq;
        struct mlx5dv_qp dv_qp;
        struct mlx5dv_obj dv_obj;
        memset(&dv_cq, 0, sizeof(dv_cq));
        memset(&dv_qp, 0, sizeof(dv_qp));
        memset(&dv_obj, 0, sizeof(dv_obj));
        dv_obj.cq.in = r->recv_cq;
        dv_obj.cq.out = &dv_cq;
        dv_obj.qp.in = r->qp;
        dv_obj.qp.out = &dv_qp;
        if (mlx5dv_init_obj(&dv_obj, MLX5DV_OBJ_CQ | MLX5DV_OBJ_QP) != 0) {
            fprintf(stderr, "raw_open_ex: mlx5dv_init_obj failed: %s\n", strerror(errno));
            return NULL;
        }
        r->dv_cq_buf = (uint8_t *)dv_cq.buf;
        r->dv_cq_dbrec = (volatile uint32_t *)dv_cq.dbrec;
        r->dv_cqe_cnt = dv_cq.cqe_cnt;
        r->dv_cqe_mask = dv_cq.cqe_cnt - 1u;
        r->dv_cqe_size = dv_cq.cqe_size;
        r->dv_cq_ci = 0;

        r->dv_rq_buf = (uint8_t *)dv_qp.rq.buf;
        r->dv_rq_dbrec = (volatile uint32_t *)dv_qp.dbrec;
        r->dv_rq_wqe_cnt = dv_qp.rq.wqe_cnt;
        r->dv_rq_mask = dv_qp.rq.wqe_cnt - 1u;
        r->dv_rq_stride = dv_qp.rq.stride;
        r->dv_rq_pi = 0;
        r->dv_rq_wr_ids = (uint32_t *)calloc(r->dv_rq_wqe_cnt, sizeof(uint32_t));

        /* Post all initial RX WQEs directly into mlx5 RQ ring & ring MLX5_RCV_DBR */
        for (uint32_t i = 0; i < rx_slots; i++) {
            dv_post_rq_one(r, i);
        }
        asm volatile("sfence" ::: "memory");
        r->dv_rq_dbrec[0] = htonl(r->dv_rq_pi & 0xffffu);
    } else {
        for (uint32_t i = 0; i < rx_slots; i++) {
            struct ibv_sge sge;
            sge.addr = (uintptr_t)(r->rx_buf + (size_t)i * rx_stride);
            sge.length = rx_stride;
            sge.lkey = r->rx_mr->lkey;
            struct ibv_recv_wr wr;
            memset(&wr, 0, sizeof(wr));
            wr.wr_id = i;
            wr.sg_list = &sge;
            wr.num_sge = 1;
            struct ibv_recv_wr *bad = NULL;
            if (ibv_post_recv(r->qp, &wr, &bad) != 0) {
                fprintf(stderr, "raw_open: initial ibv_post_recv failed at %u: %s\n", i, strerror(errno));
                return NULL;
            }
        }
    }
    return r;
}

uint8_t *raw_rx_buf(RawClient *r) { return r->rx_buf; }
uint8_t *raw_tx_buf(RawClient *r) { return r->tx_buf; }
uint32_t raw_max_inline(RawClient *r) { return r->max_inline_data; }
uint32_t raw_cqe_compress_active(RawClient *r) { return r->cqe_compress_active; }

int raw_post_send_batch(RawClient *r, const uint32_t *tx_slots, const uint32_t *lens,
                        int count, int force_sig) {
    if (count <= 0) return 0;
    if (count > 32) count = 32;
    struct ibv_sge sges[32];
    struct ibv_send_wr wrs[32];

    for (int i = 0; i < count; i++) {
        uint32_t slot = tx_slots[i];
        uint32_t len = lens[i];
        sges[i].addr = (uintptr_t)(r->tx_buf + (size_t)slot * r->tx_stride);
        sges[i].length = len;
        sges[i].lkey = r->tx_mr->lkey;

        memset(&wrs[i], 0, sizeof(wrs[i]));
        wrs[i].wr_id = slot;
        wrs[i].sg_list = &sges[i];
        wrs[i].num_sge = 1;
        wrs[i].opcode = IBV_WR_SEND;
        int flags = 0;
        if (len <= r->max_inline_data) {
            flags |= IBV_SEND_INLINE;
        }
        r->unsignaled_cnt++;
        if (force_sig || (r->unsignaled_cnt >= 64)) {
            flags |= IBV_SEND_SIGNALED;
            r->unsignaled_cnt = 0;
        }
        wrs[i].send_flags = flags;
        wrs[i].next = (i + 1 < count) ? &wrs[i + 1] : NULL;
    }
    struct ibv_send_wr *bad = NULL;
    return ibv_post_send(r->qp, &wrs[0], &bad);
}

int raw_drain_send_cq(RawClient *r) {
    struct ibv_wc wcs[32];
    return ibv_poll_cq(r->send_cq, 32, wcs);
}

typedef struct {
    uint32_t slot;
    uint32_t byte_len;
    int32_t status;
} RxComp;

static int dv_poll_rx_compressed(RawClient *r, RxComp *out, int max_n) {
    int n = 0;
    uint32_t old_ci = r->dv_cq_ci;

    while (n < max_n) {
        if (r->zip_ai) {
            volatile struct raw_mini_cqe8 *mc =
                (volatile struct raw_mini_cqe8 *)dv_cqe_at(r, r->zip_ca);
            uint32_t len = ntohl(mc[r->zip_ai & 7u].byte_cnt);
            uint16_t widx = (uint16_t)(r->zip_wqe_idx + r->zip_ai);
            out[n].slot = r->dv_rq_wr_ids[widx & r->dv_rq_mask];
            out[n].byte_len = len;
            out[n].status = 0;
            n++;

            r->zip_ai++;
            if ((r->zip_ai & 7u) == 0u) {
                uint32_t idx = r->zip_ca;
                uint32_t end = r->zip_na;
                while (idx != end) {
                    dv_cqe_at(r, idx)->op_own = MLX5_CQE_INVALIDATE_VAL;
                    idx++;
                }
                r->zip_ca = r->zip_na;
                r->zip_na += 8u;
            }
            if (r->zip_ai == r->zip_cqe_cnt) {
                uint32_t idx = r->zip_ca;
                uint32_t end = r->zip_cq_ci;
                while (idx != end) {
                    dv_cqe_at(r, idx)->op_own = MLX5_CQE_INVALIDATE_VAL;
                    idx++;
                }
                r->dv_cq_ci = r->zip_cq_ci;
                r->zip_ai = 0;
            }
            continue;
        }

        volatile struct mlx5_cqe64 *cqe = dv_cqe_at(r, r->dv_cq_ci);
        uint8_t op_own = cqe->op_own;
        uint8_t op_code = op_own >> 4;
        uint8_t exp_owner = (r->dv_cq_ci & r->dv_cqe_cnt) ? 1u : 0u;
        if (op_code == MLX5_CQE_INVALID || (op_own & 1u) != exp_owner) {
            break;
        }
        asm volatile("" ::: "memory");

        if (op_code == MLX5_CQE_RESP_ERR || op_code == MLX5_CQE_REQ_ERR) {
            uint16_t widx = ntohs(cqe->wqe_counter);
            out[n].slot = r->dv_rq_wr_ids[widx & r->dv_rq_mask];
            out[n].byte_len = 0;
            out[n].status = 1;
            r->dv_cq_ci++;
            n++;
            continue;
        }

        uint8_t fmt = (op_own >> 2) & 0x3u;
        if (fmt == MLX5_CQE_COMPRESSED_FMT) {
            uint32_t cnt = ntohl(cqe->byte_cnt);
            uint16_t widx = ntohs(cqe->wqe_counter);
            uint32_t ca = r->dv_cq_ci + 1u;
            volatile struct raw_mini_cqe8 *mc =
                (volatile struct raw_mini_cqe8 *)dv_cqe_at(r, ca);
            uint32_t len0 = ntohl(mc[0].byte_cnt);

            out[n].slot = r->dv_rq_wr_ids[widx & r->dv_rq_mask];
            out[n].byte_len = len0;
            out[n].status = 0;
            n++;

            if (cnt > 1u) {
                r->zip_cqe_cnt = cnt;
                r->zip_wqe_idx = widx;
                r->zip_ca = ca;
                r->zip_na = ca + 7u;
                r->zip_cq_ci = r->dv_cq_ci + cnt;
                r->zip_ai = 1u;
            } else {
                dv_cqe_at(r, ca)->op_own = MLX5_CQE_INVALIDATE_VAL;
                r->dv_cq_ci += cnt;
            }
        } else {
            uint16_t widx = ntohs(cqe->wqe_counter);
            uint32_t len = ntohl(cqe->byte_cnt);
            out[n].slot = r->dv_rq_wr_ids[widx & r->dv_rq_mask];
            out[n].byte_len = len;
            out[n].status = 0;
            r->dv_cq_ci++;
            n++;
        }
    }

    if (r->dv_cq_ci != old_ci) {
        asm volatile("" ::: "memory");
        r->dv_cq_dbrec[0] = htonl(r->dv_cq_ci & 0xffffffu);
    }
    return n;
}

int raw_poll_rx(RawClient *r, RxComp *out, int max_n) {
    if (max_n > 64) max_n = 64;
    if (r->cqe_compress_active) {
        return dv_poll_rx_compressed(r, out, max_n);
    }
    struct ibv_wc wcs[64];
    int n = ibv_poll_cq(r->recv_cq, max_n, wcs);
    for (int i = 0; i < n; i++) {
        out[i].slot = (uint32_t)wcs[i].wr_id;
        out[i].byte_len = wcs[i].byte_len;
        out[i].status = (int32_t)wcs[i].status;
    }
    return n;
}

int raw_repost_rx_batch(RawClient *r, const uint32_t *slots, int count) {
    if (count <= 0) return 0;
    if (count > 64) count = 64;
    if (r->cqe_compress_active) {
        for (int i = 0; i < count; i++) {
            dv_post_rq_one(r, slots[i]);
        }
        asm volatile("sfence" ::: "memory");
        r->dv_rq_dbrec[0] = htonl(r->dv_rq_pi & 0xffffu);
        return 0;
    }
    struct ibv_sge sges[64];
    struct ibv_recv_wr wrs[64];
    for (int i = 0; i < count; i++) {
        uint32_t slot = slots[i];
        sges[i].addr = (uintptr_t)(r->rx_buf + (size_t)slot * r->rx_stride);
        sges[i].length = r->rx_stride;
        sges[i].lkey = r->rx_mr->lkey;
        memset(&wrs[i], 0, sizeof(wrs[i]));
        wrs[i].wr_id = slot;
        wrs[i].sg_list = &sges[i];
        wrs[i].num_sge = 1;
        wrs[i].next = (i + 1 < count) ? &wrs[i + 1] : NULL;
    }
    struct ibv_recv_wr *bad = NULL;
    return ibv_post_recv(r->qp, &wrs[0], &bad);
}

void raw_close(RawClient *r) {
    if (!r) return;
    if (r->flow) ibv_destroy_flow(r->flow);
    if (r->qp) ibv_destroy_qp(r->qp);
    if (r->send_cq) ibv_destroy_cq(r->send_cq);
    if (r->recv_cq) ibv_destroy_cq(r->recv_cq);
    if (r->rx_mr) ibv_dereg_mr(r->rx_mr);
    if (r->tx_mr) ibv_dereg_mr(r->tx_mr);
    if (r->pd) ibv_dealloc_pd(r->pd);
    if (r->ctx) ibv_close_device(r->ctx);
    free(r->dv_rq_wr_ids);
    free(r->rx_buf);
    free(r->tx_buf);
    free(r);
}
