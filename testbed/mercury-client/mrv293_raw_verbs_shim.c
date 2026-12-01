/* Thin C FFI shim around libibverbs IBV_QPT_RAW_PACKET + ibv_create_flow (ETH src_mac steering)
 * + optional mlx5dv Direct Verbs hardware RX CQE compression (8 mini-CQEs per 64 B PCIe write)
 * + optional mlx5dv Direct Verbs TX eMPW (MLX5_OPCODE_ENHANCED_MPSW = 0x29, packing up to 14–15
 *   60 B inline packets into a single 960–1024 B WQE -> ~68.3–68.6 B/pkt H2D instead of 128 B/pkt)
 * for MRV-293 on mercury (mlx5_2, CAP_NET_RAW only; NO hugepages, NO kernel driver unbind).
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

#ifndef MLX5_OPCODE_ENHANCED_MPSW
#define MLX5_OPCODE_ENHANCED_MPSW 0x29u
#endif
#define MLX5_ETH_WQE_DATA_INLINE (1u << 31)
#define MLX5_COMP_ONLY_FIRST_ERR_VAL (1u << 2)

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
    uint32_t empw_active;
    uint32_t empw_max_pkts;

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

    /* Direct Verbs eMPW SQ + Send CQ state (active when empw_active == 1) */
    uint8_t *dv_sq_buf;
    volatile uint32_t *dv_sq_dbrec;
    uint32_t dv_sq_wqe_cnt;
    uint32_t dv_sq_mask;
    size_t dv_sq_bytes;
    uint8_t *dv_bf_reg;
    uint32_t dv_bf_size;
    uint32_t dv_bf_offset;
    uint32_t dv_sq_pi;
    uint32_t dv_sq_ci;
    uint32_t dv_sq_last_sig_pi;
    uint32_t dv_qpn_8s;
    uint16_t *dv_sq_end_pi;

    uint8_t *dv_scq_buf;
    volatile uint32_t *dv_scq_dbrec;
    uint32_t dv_scqe_cnt;
    uint32_t dv_scqe_mask;
    uint32_t dv_scqe_size;
    uint32_t dv_scq_ci;

    uint64_t empw_wqes;
    uint64_t empw_pkts;
    uint64_t empw_wqebbs;
    uint64_t send_cq_errs;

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

static inline volatile struct mlx5_cqe64 *dv_scqe_at(const RawClient *r, uint32_t ci) {
    uint32_t idx = ci & r->dv_scqe_mask;
    uint8_t *p = r->dv_scq_buf + (size_t)idx * r->dv_scqe_size + (r->dv_scqe_size - 64u);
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

static int dv_drain_send_cq(RawClient *r) {
    int n = 0;
    uint32_t old_ci = r->dv_scq_ci;
    for (int i = 0; i < 64; i++) {
        volatile struct mlx5_cqe64 *cqe = dv_scqe_at(r, r->dv_scq_ci);
        uint8_t op_own = cqe->op_own;
        uint8_t op_code = op_own >> 4;
        uint8_t exp_owner = (r->dv_scq_ci & r->dv_scqe_cnt) ? 1u : 0u;
        if (op_code == MLX5_CQE_INVALID || (op_own & 1u) != exp_owner) {
            break;
        }
        asm volatile("" ::: "memory");
        uint16_t widx = ntohs(cqe->wqe_counter);
        if (op_code == MLX5_CQE_REQ_ERR || op_code == MLX5_CQE_RESP_ERR) {
            volatile struct mlx5_err_cqe *ec = (volatile struct mlx5_err_cqe *)cqe;
            if (r->send_cq_errs < 4) {
                fprintf(stderr,
                        "raw_empw: SEND_CQ ERR op=%u widx=%u synd=0x%02x vendor=0x%02x qpn=0x%x\n",
                        (unsigned)op_code, (unsigned)widx,
                        (unsigned)ec->syndrome, (unsigned)ec->vendor_err_synd,
                        (unsigned)r->qp->qp_num);
            }
            r->send_cq_errs++;
        }
        uint16_t end_pi = r->dv_sq_end_pi[widx & r->dv_sq_mask];
        uint16_t delta = (uint16_t)(end_pi - (uint16_t)r->dv_sq_ci);
        r->dv_sq_ci += delta;
        r->dv_scq_ci++;
        n++;
    }
    if (r->dv_scq_ci != old_ci) {
        asm volatile("" ::: "memory");
        r->dv_scq_dbrec[0] = htonl(r->dv_scq_ci & 0xffffffu);
    }
    return n;
}

RawClient *raw_open_ex2(const char *dev_name, const uint8_t match_src_mac[6],
                        uint32_t rx_slots, uint32_t rx_stride,
                        uint32_t tx_slots, uint32_t tx_stride,
                        int cqe_compress, int empw_enable, int empw_max_pkts) {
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
    if (empw_max_pkts <= 0) empw_max_pkts = 14;
    if (empw_max_pkts > 15) empw_max_pkts = 15;
    r->empw_max_pkts = (uint32_t)empw_max_pkts;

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
            fprintf(stderr, "raw_open_ex2: mlx5dv_create_cq(compress fmt=%u) failed: %s, falling back\n",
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

    struct mlx5dv_qp dv_qp;
    memset(&dv_qp, 0, sizeof(dv_qp));
    int dv_qp_inited = 0;

    if (r->cqe_compress_active) {
        struct mlx5dv_cq dv_cq;
        struct mlx5dv_obj dv_obj;
        memset(&dv_cq, 0, sizeof(dv_cq));
        memset(&dv_obj, 0, sizeof(dv_obj));
        dv_obj.cq.in = r->recv_cq;
        dv_obj.cq.out = &dv_cq;
        dv_obj.qp.in = r->qp;
        dv_obj.qp.out = &dv_qp;
        if (mlx5dv_init_obj(&dv_obj, MLX5DV_OBJ_CQ | MLX5DV_OBJ_QP) != 0) {
            fprintf(stderr, "raw_open_ex2: mlx5dv_init_obj(RX CQ+QP) failed: %s\n", strerror(errno));
            return NULL;
        }
        dv_qp_inited = 1;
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
        r->dv_rq_dbrec[MLX5_RCV_DBR] = htonl(r->dv_rq_pi & 0xffffu);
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

    if (empw_enable) {
        struct mlx5dv_cq dv_scq;
        struct mlx5dv_obj dv_obj;
        memset(&dv_scq, 0, sizeof(dv_scq));
        memset(&dv_obj, 0, sizeof(dv_obj));
        dv_obj.cq.in = r->send_cq;
        dv_obj.cq.out = &dv_scq;
        uint64_t obj_type = MLX5DV_OBJ_CQ;
        if (!dv_qp_inited) {
            dv_obj.qp.in = r->qp;
            dv_obj.qp.out = &dv_qp;
            obj_type |= MLX5DV_OBJ_QP;
        }
        if (mlx5dv_init_obj(&dv_obj, obj_type) != 0) {
            fprintf(stderr, "raw_open_ex2: mlx5dv_init_obj(SCQ/QP) failed: %s\n", strerror(errno));
            return NULL;
        }
        if (!dv_qp.sq.buf || dv_qp.sq.stride != 64 || dv_qp.sq.wqe_cnt < 64 || !dv_qp.bf.reg) {
            fprintf(stderr, "raw_open_ex2: unsupported SQ geometry buf=%p stride=%u cnt=%u bf=%p\n",
                    dv_qp.sq.buf, dv_qp.sq.stride, dv_qp.sq.wqe_cnt, dv_qp.bf.reg);
            return NULL;
        }
        r->dv_sq_buf = (uint8_t *)dv_qp.sq.buf;
        r->dv_sq_dbrec = (volatile uint32_t *)dv_qp.dbrec;
        r->dv_sq_wqe_cnt = dv_qp.sq.wqe_cnt;
        r->dv_sq_mask = dv_qp.sq.wqe_cnt - 1u;
        r->dv_sq_bytes = (size_t)dv_qp.sq.wqe_cnt * 64u;
        r->dv_bf_reg = (uint8_t *)dv_qp.bf.reg;
        r->dv_bf_size = dv_qp.bf.size;
        r->dv_bf_offset = 0;
        r->dv_sq_pi = 0;
        r->dv_sq_ci = 0;
        r->dv_sq_last_sig_pi = 0;
        r->dv_qpn_8s = r->qp->qp_num << 8;
        r->dv_sq_end_pi = (uint16_t *)calloc(r->dv_sq_wqe_cnt, sizeof(uint16_t));

        r->dv_scq_buf = (uint8_t *)dv_scq.buf;
        r->dv_scq_dbrec = (volatile uint32_t *)dv_scq.dbrec;
        r->dv_scqe_cnt = dv_scq.cqe_cnt;
        r->dv_scqe_mask = dv_scq.cqe_cnt - 1u;
        r->dv_scqe_size = dv_scq.cqe_size;
        r->dv_scq_ci = 0;

        r->empw_active = 1;
    }

    return r;
}

RawClient *raw_open_ex(const char *dev_name, const uint8_t match_src_mac[6],
                       uint32_t rx_slots, uint32_t rx_stride,
                       uint32_t tx_slots, uint32_t tx_stride,
                       int cqe_compress) {
    return raw_open_ex2(dev_name, match_src_mac, rx_slots, rx_stride, tx_slots, tx_stride,
                        cqe_compress, 0, 14);
}

uint8_t *raw_rx_buf(RawClient *r) { return r->rx_buf; }
uint8_t *raw_tx_buf(RawClient *r) { return r->tx_buf; }
uint32_t raw_max_inline(RawClient *r) { return r->max_inline_data; }
uint32_t raw_cqe_compress_active(RawClient *r) { return r->cqe_compress_active; }
uint32_t raw_empw_active(RawClient *r) { return r->empw_active; }
uint32_t raw_empw_max_pkts(RawClient *r) { return r->empw_max_pkts; }
uint64_t raw_empw_wqes(RawClient *r) { return r->empw_wqes; }
uint64_t raw_empw_pkts(RawClient *r) { return r->empw_pkts; }
uint64_t raw_empw_wqebbs(RawClient *r) { return r->empw_wqebbs; }
uint64_t raw_send_cq_errs(RawClient *r) { return r->send_cq_errs; }
void raw_reset_tx_stats(RawClient *r) {
    r->empw_wqes = 0;
    r->empw_pkts = 0;
    r->empw_wqebbs = 0;
}

static int dv_post_send_empw(RawClient *r, const uint32_t *tx_slots, const uint32_t *lens,
                             int count, int force_sig) {
    if (count <= 0) return 0;
    uint32_t max_pkts = r->empw_max_pkts;

    /* Conservative WQEBB requirement upper bound for the batch */
    uint32_t max_chunks = ((uint32_t)count + max_pkts - 1u) / max_pkts;
    uint32_t need_wqebbs = max_chunks * 16u + 32u;
    uint32_t used_wqebbs = (uint32_t)(r->dv_sq_pi - r->dv_sq_ci);
    if (used_wqebbs + need_wqebbs > r->dv_sq_wqe_cnt) {
        dv_drain_send_cq(r);
        used_wqebbs = (uint32_t)(r->dv_sq_pi - r->dv_sq_ci);
        if (used_wqebbs + need_wqebbs > r->dv_sq_wqe_cnt) {
            return EAGAIN;
        }
    }

    uint8_t *sq_start = r->dv_sq_buf;
    size_t sq_bytes = r->dv_sq_bytes;
    uint8_t *sq_end = sq_start + sq_bytes;
    const uint8_t *last_wqe_ctrl = NULL;

    int pos = 0;
    while (pos < count) {
        int chunk_n = count - pos;
        if ((uint32_t)chunk_n > max_pkts) {
            chunk_n = (int)max_pkts;
        }

        uint32_t ds = 2u; /* cseg (16 B) + eseg (16 B) */
        for (int k = 0; k < chunk_n; k++) {
            uint32_t plen = lens[pos + k];
            ds += (4u + plen + 15u) >> 4;
        }
        /* Hardware 6-bit ds limit (<= 63) */
        while (ds > 63u && chunk_n > 1) {
            chunk_n--;
            ds = 2u;
            for (int k = 0; k < chunk_n; k++) {
                uint32_t plen = lens[pos + k];
                ds += (4u + plen + 15u) >> 4;
            }
        }

        uint32_t wqebbs = (ds + 3u) >> 2;
        uint32_t wqe_idx = r->dv_sq_pi & r->dv_sq_mask;
        uint8_t *wqe = sq_start + (size_t)wqe_idx * 64u;

        int is_last_chunk = (pos + chunk_n >= count);
        int sig = (force_sig && is_last_chunk) ||
                  ((uint32_t)(r->dv_sq_pi + wqebbs - r->dv_sq_last_sig_pi) >= 256u);

        struct mlx5_wqe_ctrl_seg *ctrl = (struct mlx5_wqe_ctrl_seg *)wqe;
        ctrl->opmod_idx_opcode = htonl(((r->dv_sq_pi & 0xffffu) << 8) | MLX5_OPCODE_ENHANCED_MPSW);
        ctrl->qpn_ds = htonl(r->dv_qpn_8s | (ds & 0x3fu));
        ctrl->signature = 0;
        ctrl->dci_stream_channel_id = 0;
        ctrl->fm_ce_se = sig ? MLX5_WQE_CTRL_CQ_UPDATE : MLX5_COMP_ONLY_FIRST_ERR_VAL;
        ctrl->imm = 0;

        /* 16 B Ethernet segment (no offloads, no inline header in eseg) */
        uint64_t *eseg64 = (uint64_t *)(wqe + 16);
        eseg64[0] = 0;
        eseg64[1] = 0;

        uint8_t *pdst = wqe + 32;
        for (int k = 0; k < chunk_n; k++) {
            if (pdst >= sq_end) {
                pdst -= sq_bytes;
            }
            uint32_t plen = lens[pos + k];
            const uint8_t *src = r->tx_buf + (size_t)tx_slots[pos + k] * r->tx_stride;

            /* 4 B inline byte_count header (always within 16 B aligned segment) */
            *(uint32_t *)pdst = htonl(plen | MLX5_ETH_WQE_DATA_INLINE);
            pdst += 4;

            size_t rem = (size_t)(sq_end - pdst);
            if (plen <= rem) {
                memcpy(pdst, src, plen);
                pdst += plen;
            } else {
                memcpy(pdst, src, rem);
                memcpy(sq_start, src + rem, plen - rem);
                pdst = sq_start + (plen - rem);
            }

            size_t off = (size_t)(pdst - sq_start);
            off = (off + 15u) & ~(size_t)15u;
            if (off >= sq_bytes) {
                off -= sq_bytes;
            }
            pdst = sq_start + off;
        }

        uint32_t next_pi = r->dv_sq_pi + wqebbs;
        r->dv_sq_end_pi[wqe_idx] = (uint16_t)next_pi;
        r->dv_sq_pi = next_pi;
        if (sig) {
            r->dv_sq_last_sig_pi = next_pi;
        }
        last_wqe_ctrl = wqe;
        r->empw_wqes++;
        r->empw_pkts += (uint64_t)chunk_n;
        r->empw_wqebbs += (uint64_t)wqebbs;
        pos += chunk_n;
    }

    /* Ring SQ doorbell record + BlueFlame UAR once for the entire batch */
    asm volatile("sfence" ::: "memory");
    r->dv_sq_dbrec[MLX5_SND_DBR] = htonl(r->dv_sq_pi & 0xffffu);
    asm volatile("sfence" ::: "memory");
    uint64_t bf_val = *(const uint64_t *)last_wqe_ctrl;
    *(volatile uint64_t *)(r->dv_bf_reg + r->dv_bf_offset) = bf_val;
    if (r->dv_bf_size) {
        r->dv_bf_offset ^= r->dv_bf_size;
    }
    asm volatile("sfence" ::: "memory");
    return 0;
}

int raw_post_send_batch(RawClient *r, const uint32_t *tx_slots, const uint32_t *lens,
                        int count, int force_sig) {
    if (count <= 0) return 0;
    if (r->empw_active) {
        return dv_post_send_empw(r, tx_slots, lens, count, force_sig);
    }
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
    if (r->empw_active) {
        return dv_drain_send_cq(r);
    }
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
        r->dv_rq_dbrec[MLX5_RCV_DBR] = htonl(r->dv_rq_pi & 0xffffu);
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
    free(r->dv_sq_end_pi);
    free(r->rx_buf);
    free(r->tx_buf);
    free(r);
}
