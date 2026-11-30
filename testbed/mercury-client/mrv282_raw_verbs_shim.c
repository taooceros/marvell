/* Thin C FFI shim around libibverbs IBV_QPT_RAW_PACKET + ibv_create_flow (ETH src_mac steering)
 * for MRV-282 pure 64 B raw Ethernet Maglev benchmarking on mercury (mlx5_2, CAP_NET_RAW only;
 * NO hugepages, NO kernel driver unbind).
 */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <errno.h>
#include <arpa/inet.h>
#include <infiniband/verbs.h>

typedef struct {
    struct ibv_context *ctx;
    struct ibv_pd *pd;
    struct ibv_cq *send_cq;
    struct ibv_cq *recv_cq;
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
} RawClient;

struct raw_eth_flow {
    struct ibv_flow_attr attr;
    struct ibv_flow_spec_eth eth;
};
_Static_assert(sizeof(struct raw_eth_flow) == sizeof(struct ibv_flow_attr) + sizeof(struct ibv_flow_spec_eth),
               "raw_eth_flow must have no inter-member padding");
RawClient *raw_open(const char *dev_name, const uint8_t match_src_mac[6],
                    uint32_t rx_slots, uint32_t rx_stride,
                    uint32_t tx_slots, uint32_t tx_stride) {
    int n_dev = 0;
    struct ibv_device **devs = ibv_get_device_list(&n_dev);
    if (!devs) {
        fprintf(stderr, "raw_open: ibv_get_device_list failed: %s\n", strerror(errno));
        return NULL;
    }
    struct ibv_device *chosen = NULL;
    for (int i = 0; i < n_dev; i++) {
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
    r->recv_cq = ibv_create_cq(r->ctx, (int)rx_slots * 2, NULL, NULL, 0);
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

    /* Install per-thread hardware flow rule steering replies by unique untouched Eth src_mac + IPv4 */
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
        fprintf(stderr, "raw_open: ibv_create_flow(src_mac=%02x:%02x:%02x:%02x:%02x:%02x) failed: %s\n",
                match_src_mac[0], match_src_mac[1], match_src_mac[2],
                match_src_mac[3], match_src_mac[4], match_src_mac[5], strerror(errno));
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

    /* Pre-post all RX buffers */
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
    return r;
}

uint8_t *raw_rx_buf(RawClient *r) { return r->rx_buf; }
uint8_t *raw_tx_buf(RawClient *r) { return r->tx_buf; }
uint32_t raw_max_inline(RawClient *r) { return r->max_inline_data; }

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
    int n = ibv_poll_cq(r->send_cq, 32, wcs);
    return n;
}

typedef struct {
    uint32_t slot;
    uint32_t byte_len;
    int32_t status;
} RxComp;

int raw_poll_rx(RawClient *r, RxComp *out, int max_n) {
    if (max_n > 64) max_n = 64;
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
    free(r->rx_buf);
    free(r->tx_buf);
    free(r);
}
