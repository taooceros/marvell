/* Headers bindgen parses. DPDK's fast path (rx/tx burst, mbuf alloc/free,
 * rdtsc) is static inline; bindgen's wrap_static_fns turns every allowlisted
 * static inline function, including the helpers below, into an exported C
 * symbol that build.rs compiles with DPDK's own CFLAGS.
 */
#include <rte_cycles.h>
#include <rte_dmadev.h>
#include <rte_eal.h>
#include <rte_errno.h>
#include <rte_ethdev.h>
#ifdef __x86_64__
#include <bus_pci_driver.h>
#endif
#include <rte_launch.h>
#include <rte_lcore.h>
#include <rte_mbuf.h>
#include <rte_memory.h>
#include <rte_memzone.h>
#include <rte_mempool.h>
#ifdef __aarch64__
#include <rte_eventdev.h>
#endif

/* rte_errno is a per-lcore TLS variable. */
static inline int dpdk_sys_errno(void) { return rte_errno; }

/* Macros, kept in C so field layout never leaks into Rust. */
static inline uint8_t *dpdk_sys_mbuf_data(struct rte_mbuf *m) { return rte_pktmbuf_mtod(m, uint8_t *); }
static inline uint16_t dpdk_sys_mbuf_data_len(const struct rte_mbuf *m) { return rte_pktmbuf_data_len(m); }
static inline uint32_t dpdk_sys_mbuf_pkt_len(const struct rte_mbuf *m) { return rte_pktmbuf_pkt_len(m); }
static inline uint16_t dpdk_sys_mbuf_nb_segs(const struct rte_mbuf *m) { return m->nb_segs; }
static inline uint64_t dpdk_sys_mbuf_ol_flags(const struct rte_mbuf *m) { return m->ol_flags; }
static inline struct rte_mbuf *dpdk_sys_mbuf_next(struct rte_mbuf *m) { return m->next; }
static inline uint16_t dpdk_sys_mbuf_buf_len(const struct rte_mbuf *m) { return m->buf_len; }
static inline uint16_t dpdk_sys_mbuf_data_off(const struct rte_mbuf *m) { return m->data_off; }
static inline uint8_t *dpdk_sys_mbuf_buf_addr(struct rte_mbuf *m) { return (uint8_t *)m->buf_addr; }
static inline uint64_t dpdk_sys_mbuf_iova(const struct rte_mbuf *m) { return rte_pktmbuf_iova(m); }
static inline uint16_t dpdk_sys_mbuf_default_buf_size(void) { return RTE_MBUF_DEFAULT_BUF_SIZE; }
static inline unsigned int dpdk_sys_max_lcore(void) { return RTE_MAX_LCORE; }
static inline unsigned int dpdk_sys_lcore_id(void) { return rte_lcore_id(); }
static inline unsigned int dpdk_sys_mempool_in_use_count(const struct rte_mempool *mp) {
	return rte_mempool_in_use_count(mp);
}
static inline int dpdk_sys_pktmbuf_alloc_bulk(struct rte_mempool *mp, struct rte_mbuf **mbufs, unsigned int count) {
	return rte_pktmbuf_alloc_bulk(mp, mbufs, count);
}
static inline void dpdk_sys_pktmbuf_set_len(struct rte_mbuf *m, uint16_t len) {
	m->data_len = len;
	m->pkt_len = len;
}
static inline unsigned int dpdk_sys_mempool_avail_count(const struct rte_mempool *mp) {
	return rte_mempool_avail_count(mp);
}
static inline uint64_t dpdk_sys_mempool_pool_id(const struct rte_mempool *mp) {
	return mp ? mp->pool_id : 0ULL;
}

/* Chain `tail` onto `head` for multi-segment TX frames (MTU=9000 scatter/gather). */
static inline int dpdk_sys_mbuf_chain(struct rte_mbuf *head, struct rte_mbuf *tail) {
	return rte_pktmbuf_chain(head, tail);
}
/* Trim `len` bytes from the end of `m`. */
static inline int dpdk_sys_mbuf_trim(struct rte_mbuf *m, uint16_t len) {
	return rte_pktmbuf_trim(m, len);
}
/* Copy full multi-segment mbuf payload into linear buffer `dst` (up to `cap`). */
static inline uint32_t dpdk_sys_mbuf_read_linear(const struct rte_mbuf *m, uint8_t *dst, uint32_t cap) {
	uint32_t copied = 0;
	const struct rte_mbuf *seg = m;
	while (seg && copied < cap) {
		uint32_t n = seg->data_len;
		if (copied + n > cap)
			n = cap - copied;
		const uint8_t *src = rte_pktmbuf_mtod(seg, const uint8_t *);
		for (uint32_t i = 0; i < n; i++)
			dst[copied + i] = src[i];
		copied += n;
		seg = seg->next;
	}
	return copied;
}

/* Stamp every 8-byte word across the entire data room of every segment in `m`
 * with a pre-free poison pattern to catch any CQE-before-payload DMA race.
 */
static inline void dpdk_sys_mbuf_poison_all_segs(struct rte_mbuf *m, uint64_t tag) {
	struct rte_mbuf *seg = m;
	uint64_t seg_idx = 0;
	while (seg) {
		uint8_t *base = (uint8_t *)seg->buf_addr;
		uint32_t blen = seg->buf_len;
		uint64_t *p = (uint64_t *)base;
		uint32_t nwords = blen >> 3;
		uint64_t pat = 0xDEAD0000BEEF0000ULL ^ (tag << 16) ^ (seg_idx << 8);
		for (uint32_t i = 0; i < nwords; i++) {
			p[i] = pat ^ (uint64_t)i;
		}
		seg = seg->next;
		seg_idx++;
	}
}

/* Physically contiguous, `align`-aligned memzone for buffers a device reaches by address. */
static inline const struct rte_memzone *
dpdk_sys_memzone_reserve_contig(const char *name, size_t len, int socket, unsigned int align)
{
	return rte_memzone_reserve_aligned(name, len, socket, RTE_MEMZONE_IOVA_CONTIG, align);
}
static inline void *dpdk_sys_memzone_addr(const struct rte_memzone *mz) { return mz->addr; }
static inline uint64_t dpdk_sys_memzone_iova(const struct rte_memzone *mz) { return mz->iova; }

static inline int
dpdk_sys_dma_setup_pcie(int16_t dev, uint16_t nb_desc, bool to_host, uint8_t coreid, uint8_t pfid,
			uint16_t vfid)
{
	struct rte_dma_conf conf = { .nb_vchans = 1 };
	struct rte_dma_vchan_conf qconf = {
		.direction = to_host ? RTE_DMA_DIR_MEM_TO_DEV : RTE_DMA_DIR_DEV_TO_MEM,
		.nb_desc = nb_desc,
	};
	struct rte_dma_port_param *port = to_host ? &qconf.dst_port : &qconf.src_port;
	int rc;

	port->port_type = RTE_DMA_PORT_PCIE;
	port->pcie.coreid = coreid;
	port->pcie.pfid = pfid;
	port->pcie.vfen = vfid != 0;
	port->pcie.vfid = vfid;
	rc = rte_dma_configure(dev, &conf);
	return rc < 0 ? rc : rte_dma_vchan_setup(dev, 0, &qconf);
}
/* Two-vchan bidirectional dmadev on a single DPI VF:
 *   vchan 0 = ToHost  (RTE_DMA_DIR_MEM_TO_DEV, posted PCIe writes)
 *   vchan 1 = FromHost (RTE_DMA_DIR_DEV_TO_MEM, PCIe reads)
 */
static inline int
dpdk_sys_dma_setup_pcie_bidir(int16_t dev, uint16_t nb_desc, uint8_t coreid, uint8_t pfid,
			      uint16_t vfid)
{
	struct rte_dma_conf conf = { .nb_vchans = 2 };
	struct rte_dma_vchan_conf qto = {
		.direction = RTE_DMA_DIR_MEM_TO_DEV,
		.nb_desc = nb_desc,
	};
	struct rte_dma_vchan_conf qfrom = {
		.direction = RTE_DMA_DIR_DEV_TO_MEM,
		.nb_desc = nb_desc,
	};
	int rc;

	qto.dst_port.port_type = RTE_DMA_PORT_PCIE;
	qto.dst_port.pcie.coreid = coreid;
	qto.dst_port.pcie.pfid = pfid;
	qto.dst_port.pcie.vfen = vfid != 0;
	qto.dst_port.pcie.vfid = vfid;

	qfrom.src_port.port_type = RTE_DMA_PORT_PCIE;
	qfrom.src_port.pcie.coreid = coreid;
	qfrom.src_port.pcie.pfid = pfid;
	qfrom.src_port.pcie.vfen = vfid != 0;
	qfrom.src_port.pcie.vfid = vfid;

	rc = rte_dma_configure(dev, &conf);
	if (rc < 0)
		return rc;
	rc = rte_dma_vchan_setup(dev, 0, &qto);
	if (rc < 0)
		return rc;
	return rte_dma_vchan_setup(dev, 1, &qfrom);
}

static inline int
dpdk_sys_eth_dev_configure_rss(uint16_t port_id, uint16_t nb_rx_q, uint16_t nb_tx_q, bool enable_rss, uint64_t *applied_hf)
{
	struct rte_eth_conf conf;
	memset(&conf, 0, sizeof(conf));
	uint64_t hf = 0;
	if (enable_rss && nb_rx_q > 1) {
		struct rte_eth_dev_info info;
		int rc = rte_eth_dev_info_get(port_id, &info);
		if (rc < 0)
			return rc;
		uint64_t want = RTE_ETH_RSS_NONFRAG_IPV4_UDP | RTE_ETH_RSS_IPV4;
		hf = want & info.flow_type_rss_offloads;
		conf.rxmode.mq_mode = RTE_ETH_MQ_RX_RSS;
		conf.rx_adv_conf.rss_conf.rss_key = NULL;
		conf.rx_adv_conf.rss_conf.rss_key_len = 0;
		conf.rx_adv_conf.rss_conf.rss_hf = hf;
	}
	if (applied_hf)
		*applied_hf = hf;
	return rte_eth_dev_configure(port_id, nb_rx_q, nb_tx_q, &conf);
}
static inline int
dpdk_sys_eth_dev_configure_rss_tx(uint16_t port_id, uint16_t nb_rx_q, uint16_t nb_tx_q,
				  bool enable_rss, uint64_t tx_offloads, uint64_t *applied_hf)
{
	struct rte_eth_conf conf;
	memset(&conf, 0, sizeof(conf));
	uint64_t hf = 0;
	if (enable_rss && nb_rx_q > 1) {
		struct rte_eth_dev_info info;
		int rc = rte_eth_dev_info_get(port_id, &info);
		if (rc < 0)
			return rc;
		uint64_t want = RTE_ETH_RSS_NONFRAG_IPV4_UDP | RTE_ETH_RSS_IPV4;
		hf = want & info.flow_type_rss_offloads;
		conf.rxmode.mq_mode = RTE_ETH_MQ_RX_RSS;
		conf.rx_adv_conf.rss_conf.rss_key = NULL;
		conf.rx_adv_conf.rss_conf.rss_key_len = 0;
		conf.rx_adv_conf.rss_conf.rss_hf = hf;
	}
	conf.txmode.offloads = tx_offloads;
	if (applied_hf)
		*applied_hf = hf;
	return rte_eth_dev_configure(port_id, nb_rx_q, nb_tx_q, &conf);
}
/* Extended port configuration helper (MTU, loopback, scatter, RX cksum, TX multi-seg). */
static inline int
dpdk_sys_eth_dev_configure_ex(uint16_t port_id, uint16_t nb_rx_q, uint16_t nb_tx_q,
			      uint32_t mtu, int lpbk_mode, uint64_t rx_offloads,
			      uint64_t tx_offloads)
{
	struct rte_eth_conf conf;
	memset(&conf, 0, sizeof(conf));
	conf.lpbk_mode = (uint32_t)lpbk_mode;
	conf.rxmode.mtu = mtu;
	conf.rxmode.offloads = rx_offloads;
	conf.txmode.offloads = tx_offloads;
	return rte_eth_dev_configure(port_id, nb_rx_q, nb_tx_q, &conf);
}

static inline uint64_t dpdk_sys_rx_offload_scatter(void) { return RTE_ETH_RX_OFFLOAD_SCATTER; }
static inline uint64_t dpdk_sys_rx_offload_udp_cksum(void) { return RTE_ETH_RX_OFFLOAD_UDP_CKSUM; }
static inline uint64_t dpdk_sys_rx_offload_ipv4_cksum(void) { return RTE_ETH_RX_OFFLOAD_IPV4_CKSUM; }
static inline uint64_t dpdk_sys_rx_offload_keep_crc(void) { return RTE_ETH_RX_OFFLOAD_KEEP_CRC; }
static inline uint64_t dpdk_sys_tx_offload_multi_segs(void) { return RTE_ETH_TX_OFFLOAD_MULTI_SEGS; }
static inline uint64_t dpdk_sys_tx_offload_mbuf_fast_free(void) { return RTE_ETH_TX_OFFLOAD_MBUF_FAST_FREE; }
static inline uint64_t dpdk_sys_tx_offload_mt_lockfree(void) { return RTE_ETH_TX_OFFLOAD_MT_LOCKFREE; }
static inline uint64_t dpdk_sys_tx_offload_ipv4_cksum(void) { return RTE_ETH_TX_OFFLOAD_IPV4_CKSUM; }
static inline uint64_t dpdk_sys_tx_offload_tcp_cksum(void) { return RTE_ETH_TX_OFFLOAD_TCP_CKSUM; }
static inline uint64_t dpdk_sys_tx_offload_tcp_tso(void) { return RTE_ETH_TX_OFFLOAD_TCP_TSO; }
static inline uint64_t dpdk_sys_mbuf_tx_tso_flags(void) {
	return RTE_MBUF_F_TX_IPV4 | RTE_MBUF_F_TX_IP_CKSUM | RTE_MBUF_F_TX_TCP_CKSUM | RTE_MBUF_F_TX_TCP_SEG;
}
static inline void dpdk_sys_mbuf_set_tso(struct rte_mbuf *m, uint16_t l2_len, uint16_t l3_len,
					 uint16_t l4_len, uint16_t tso_segsz, uint64_t ol_flags) {
	m->l2_len = l2_len;
	m->l3_len = l3_len;
	m->l4_len = l4_len;
	m->tso_segsz = tso_segsz;
	m->ol_flags = ol_flags;
}
static inline void dpdk_sys_mbuf_set_refcnt(struct rte_mbuf *m, uint16_t refcnt) {
	rte_mbuf_refcnt_set(m, refcnt);
}

static inline int
dpdk_sys_eth_dev_configure_fast(uint16_t port_id, uint16_t nb_rx_q, uint16_t nb_tx_q,
				bool enable_rss, bool fast_free, uint64_t *applied_hf,
				uint64_t *applied_tx_offloads)
{
	struct rte_eth_conf conf;
	struct rte_eth_dev_info info;
	memset(&conf, 0, sizeof(conf));
	int rc = rte_eth_dev_info_get(port_id, &info);
	if (rc < 0)
		return rc;
	uint64_t hf = 0;
	if (enable_rss && nb_rx_q > 1) {
		uint64_t want = RTE_ETH_RSS_NONFRAG_IPV4_UDP | RTE_ETH_RSS_IPV4;
		hf = want & info.flow_type_rss_offloads;
		conf.rxmode.mq_mode = RTE_ETH_MQ_RX_RSS;
		conf.rx_adv_conf.rss_conf.rss_key = NULL;
		conf.rx_adv_conf.rss_conf.rss_key_len = 0;
		conf.rx_adv_conf.rss_conf.rss_hf = hf;
	}
	uint64_t tx_off = 0;
	if (fast_free && (info.tx_offload_capa & RTE_ETH_TX_OFFLOAD_MBUF_FAST_FREE)) {
		tx_off |= RTE_ETH_TX_OFFLOAD_MBUF_FAST_FREE;
	}
	conf.txmode.offloads = tx_off;
	if (applied_hf)
		*applied_hf = hf;
	if (applied_tx_offloads)
		*applied_tx_offloads = tx_off;
	return rte_eth_dev_configure(port_id, nb_rx_q, nb_tx_q, &conf);
}

static inline int
dpdk_sys_eth_dev_tx_queue_setup_fast(uint16_t port_id, uint16_t tx_queue_id, uint16_t nb_tx_desc,
				     unsigned int socket_id, uint64_t tx_offloads)
{
	struct rte_eth_dev_info info;
	int rc = rte_eth_dev_info_get(port_id, &info);
	if (rc < 0)
		return rc;
	struct rte_eth_txconf txq_conf = info.default_txconf;
	txq_conf.offloads = tx_offloads;
	return rte_eth_tx_queue_setup(port_id, tx_queue_id, nb_tx_desc, socket_id, &txq_conf);
}

static inline int dpdk_sys_eth_disable_flow_ctrl(uint16_t port_id)
{
	struct rte_eth_fc_conf fc;
	memset(&fc, 0, sizeof(fc));
	int rc = rte_eth_dev_flow_ctrl_get(port_id, &fc);
	if (rc < 0)
		return rc;
	fc.mode = RTE_ETH_FC_NONE;
	fc.autoneg = 0;
	return rte_eth_dev_flow_ctrl_set(port_id, &fc);
}

/* BAR0 virtual address of a started PCI ethdev port (x86_64 host MMIO probes). */
static inline void *dpdk_sys_port_bar0(uint16_t port)
{
#ifdef __x86_64__
	struct rte_eth_dev_info info;
	if (rte_eth_dev_info_get(port, &info) != 0 || info.device == NULL)
		return NULL;
	return RTE_DEV_TO_PCI(info.device)->mem_resource[0].addr;
#else
	(void)port;
	return NULL;
#endif
}

/* ---------------------------------------------------------------------------
 * MRV-161 / MRV-170: CN106 NIX0 coherent CQE peek / direct / hardened direct
 * helpers (opt-in experiment wrappers; zero modifications to marvell-dpdk).
 *
 * Layout of `struct cn10k_eth_rxq` prefix verified byte-for-byte against
 * sysroot-card `dpdk-24.11-cn10k` (`librte_net_cnxk.a`) and
 * `marvell-dpdk/drivers/net/cnxk/cn10k_rxtx.h:70-87`.
 * --------------------------------------------------------------------------- */
struct dpdk_sys_cn10k_rxq_info {
	uint64_t mbuf_initializer;
	uint64_t desc;
	uint64_t cq_door;
	uint64_t wdata;
	uint64_t cq_status;
	uint32_t head;
	uint32_t qmask;
	uint32_t available;
	uint16_t data_off;
	uint32_t init_nonzero_w0;
	uint32_t init_nonzero_w9;
	uint32_t init_nonzero_w10_15;
};

struct dpdk_sys_cq_oracle {
	uint64_t raw_reg;
	uint32_t hw_head;
	uint32_t hw_tail;
	uint32_t sw_head;
	uint32_t sw_avail;
	uint32_t cq_err;
	uint32_t op_err;
	uint32_t free_dirty_w0;
	uint32_t free_dirty_w9;
	uint32_t free_dirty_w10_15;
	uint32_t hw_pending;
};

struct dpdk_sys_cqe_peek_stats {
	uint64_t calls;
	uint64_t peek_empty;
	uint64_t peek_hit;
	uint64_t peek_hit_ldadda_zero;
	uint64_t ldadda_calls;
	uint64_t ldadda_ticks_total;
	uint64_t pkts_popped;
	uint64_t w9_zero_on_w0_hit;
	uint64_t w2_zero_on_w0_hit;
	uint64_t w9_wait_retries;
	uint64_t cqe_type_hist[16];
	/* MRV-170 hardened direct safety counters */
	uint64_t mseg_pkts;
	uint64_t mseg_total_segs;
	uint64_t w10_15_zero_on_w9_hit;
	uint64_t w10_15_wait_retries;
	uint64_t fallback_ldadda;
	uint64_t w0_ahead_of_tail;
	uint64_t non_rx_cqes;
	uint64_t err_rx_cqes;
	uint64_t zero_seg_err_cqes;
	uint64_t err_pkts_freed;
	uint64_t last_err_w0;
	uint64_t last_err_w1;
	uint64_t last_err_w8;
	uint64_t last_err_w9;
	uint64_t watchdog_ldadda;
	uint64_t watchdog_head_mismatch;
	uint64_t cq_err_seen;
	uint64_t op_err_seen;
	uint64_t pkts_since_watchdog;
	uint32_t fatal_cq_err;
	uint32_t _pad;
};

#ifdef __aarch64__
struct dpdk_sys_cn10k_rxq {
	uint64_t mbuf_initializer; /* +0x00 */
	uintptr_t desc;            /* +0x08 */
	void *lookup_mem;          /* +0x10 */
	uintptr_t cq_door;         /* +0x18 */
	uint64_t wdata;            /* +0x20 */
	int64_t *cq_status;        /* +0x28 */
	uint32_t head;             /* +0x30 */
	uint32_t qmask;            /* +0x34 */
	uint32_t available;        /* +0x38 */
	uint16_t data_off;         /* +0x3c */
};

static inline int
dpdk_sys_cn10k_rx_drop_re_set(uint16_t port_id, int ena)
{
	(void)port_id;
	(void)ena;
	return -95; /* -EOPNOTSUPP without private ethdev_driver.h */
}

static inline void
dpdk_sys_zero_cqe_full(uint64_t *cq)
{
	/* Zero all 16 x u64 (128 B = 2 cache lines) using paired zero stores. */
	asm volatile(
		"stp xzr, xzr, [%0, #0]\n\t"
		"stp xzr, xzr, [%0, #16]\n\t"
		"stp xzr, xzr, [%0, #32]\n\t"
		"stp xzr, xzr, [%0, #48]\n\t"
		"stp xzr, xzr, [%0, #64]\n\t"
		"stp xzr, xzr, [%0, #80]\n\t"
		"stp xzr, xzr, [%0, #96]\n\t"
		"stp xzr, xzr, [%0, #112]\n\t"
		:
		: "r"(cq)
		: "memory");
}

static inline uint64_t
dpdk_sys_ldadda_cq_status(struct dpdk_sys_cn10k_rxq *rxq)
{
	uint64_t reg;
	uint64_t wdata = rxq->wdata;
	asm volatile("ldadda %x[i], %x[r], [%[b]]"
		     : [r] "=r"(reg), "+m"(*rxq->cq_status)
		     : [i] "r"(wdata), [b] "r"(rxq->cq_status)
		     : "memory");
	return reg;
}

static inline int
dpdk_sys_cn10k_rxq_inspect(uint16_t port_id, uint16_t queue_id,
			   struct dpdk_sys_cn10k_rxq_info *out)
{
	struct rte_eth_fp_ops *p = &rte_eth_fp_ops[port_id];
	struct dpdk_sys_cn10k_rxq *rxq = (struct dpdk_sys_cn10k_rxq *)p->rxq.data[queue_id];
	if (!rxq || !out)
		return -1;
	out->mbuf_initializer = rxq->mbuf_initializer;
	out->desc = (uint64_t)rxq->desc;
	out->cq_door = (uint64_t)rxq->cq_door;
	out->wdata = rxq->wdata;
	out->cq_status = (uint64_t)(uintptr_t)rxq->cq_status;
	out->head = rxq->head;
	out->qmask = rxq->qmask;
	out->available = rxq->available;
	out->data_off = rxq->data_off;
	out->init_nonzero_w0 = 0;
	out->init_nonzero_w9 = 0;
	out->init_nonzero_w10_15 = 0;
	for (uint32_t i = 0; i <= rxq->qmask; i++) {
		const uint64_t *cq = (const uint64_t *)(rxq->desc + ((uintptr_t)i << 7));
		if (cq[0] != 0)
			out->init_nonzero_w0++;
		if (cq[9] != 0)
			out->init_nonzero_w9++;
		for (int w = 10; w < 16; w++) {
			if (cq[w] != 0) {
				out->init_nonzero_w10_15++;
				break;
			}
		}
	}
	return 0;
}

/* Oracle check via LDADDA NIX_LF_CQ_OP_STATUS + scan of all free slots [hw_tail..hw_head). */
static inline int
dpdk_sys_cn10k_cq_oracle_check(uint16_t port_id, uint16_t queue_id,
			       struct dpdk_sys_cq_oracle *out)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	if (!rxq || !out)
		return -1;
	uint64_t reg = dpdk_sys_ldadda_cq_status(rxq);
	uint32_t qmask = rxq->qmask;
	uint32_t hw_tail = (uint32_t)(reg & 0xFFFFFu);
	uint32_t hw_head = (uint32_t)((reg >> 20) & 0xFFFFFu);
	uint32_t pending = (hw_tail < hw_head) ? (hw_tail - hw_head + qmask + 1) : (hw_tail - hw_head);

	out->raw_reg = reg;
	out->hw_head = hw_head;
	out->hw_tail = hw_tail;
	out->sw_head = rxq->head;
	out->sw_avail = rxq->available;
	out->cq_err = (uint32_t)((reg >> 46) & 1ULL);
	out->op_err = (uint32_t)((reg >> 63) & 1ULL);
	out->hw_pending = pending;
	out->free_dirty_w0 = 0;
	out->free_dirty_w9 = 0;
	out->free_dirty_w10_15 = 0;

	/* Free slots are [hw_tail .. hw_head) mod (qmask+1); if pending==0, all slots are free. */
	uint32_t total = qmask + 1;
	uint32_t nfree = total - pending;
	for (uint32_t k = 0; k < nfree; k++) {
		uint32_t idx = (hw_tail + k) & qmask;
		const uint64_t *cq = (const uint64_t *)(rxq->desc + ((uintptr_t)idx << 7));
		uint64_t w0, w9;
		asm volatile("ldar %0, [%1]" : "=r"(w0) : "r"(cq) : "memory");
		asm volatile("ldar %0, [%1]" : "=r"(w9) : "r"(cq + 9) : "memory");
		if (w0 != 0)
			out->free_dirty_w0++;
		if (w9 != 0)
			out->free_dirty_w9++;
		for (int w = 10; w < 16; w++) {
			if (cq[w] != 0) {
				out->free_dirty_w10_15++;
				break;
			}
		}
	}
	return 0;
}

/* Sync sw_head with authoritative HW head and scrub all free slots [hw_tail..hw_head) across 128 B.
 * Must be called at startup and after any dev_stop/dev_start/rx_queue_stop/flush transition.
 */
static inline int
dpdk_sys_cn10k_cqe_direct_sync(uint16_t port_id, uint16_t queue_id,
			       struct dpdk_sys_cq_oracle *out)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	if (!rxq)
		return -1;
	struct dpdk_sys_cq_oracle tmp;
	if (!out)
		out = &tmp;
	dpdk_sys_cn10k_cq_oracle_check(port_id, queue_id, out);
	if (out->cq_err || out->op_err)
		return -2;
	rxq->head = out->hw_head;
	rxq->available = 0;

	uint32_t qmask = rxq->qmask;
	uint32_t total = qmask + 1;
	uint32_t nfree = total - out->hw_pending;
	for (uint32_t k = 0; k < nfree; k++) {
		uint32_t idx = (out->hw_tail + k) & qmask;
		uint64_t *cq = (uint64_t *)(rxq->desc + ((uintptr_t)idx << 7));
		dpdk_sys_zero_cqe_full(cq);
	}
	asm volatile("dmb oshst" ::: "memory");
	return 0;
}

/* Read raw 16 words of CQE at slot `slot_idx` (mod qsize). */
static inline int
dpdk_sys_cn10k_cq_read_slot(uint16_t port_id, uint16_t queue_id, uint32_t slot_idx, uint64_t out[16])
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	if (!rxq || !out)
		return -1;
	uint32_t idx = slot_idx & rxq->qmask;
	const uint64_t *cq = (const uint64_t *)(rxq->desc + ((uintptr_t)idx << 7));
	for (int i = 0; i < 16; i++) {
		asm volatile("ldar %0, [%1]" : "=r"(out[i]) : "r"(cq + i) : "memory");
	}
	return 0;
}

/* Inject synthetic CQE at current rxq->head (ONLY for controlled isolated B2 deadlock unit test
 * on a stopped/idle RQ where HW will not write to this slot).
 */
static inline int
dpdk_sys_cn10k_cq_write_slot(uint16_t port_id, uint16_t queue_id, uint32_t slot_idx,
			     const uint64_t words[16])
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	if (!rxq || !words)
		return -1;
	uint32_t idx = slot_idx & rxq->qmask;
	uint64_t *cq = (uint64_t *)(rxq->desc + ((uintptr_t)idx << 7));
	for (int i = 0; i < 16; i++)
		cq[i] = words[i];
	asm volatile("dmb oshst" ::: "memory");
	return 0;
}

/* Controlled destructive test (B3 isolated sub-test): ring cq_door with +1 on an empty CQ to
 * trigger hardware NIX_CQERRINT_DOOR_ERR and inspect whether CQ_OP_STATUS latches CQ_ERR (bit 46).
 */
static inline uint64_t
dpdk_sys_cn10k_cq_trigger_door_err(uint16_t port_id, uint16_t queue_id)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	if (!rxq)
		return 0;
	*(volatile uint64_t *)rxq->cq_door = rxq->wdata | 1ULL;
	asm volatile("dsb osh" ::: "memory");
	return dpdk_sys_ldadda_cq_status(rxq);
}

static inline int
dpdk_sys_eth_rx_burst_mode_str(uint16_t port_id, uint16_t queue_id, char *buf, size_t len)
{
	struct rte_eth_burst_mode mode;
	int rc = rte_eth_rx_burst_mode_get(port_id, queue_id, &mode);
	if (rc != 0) {
		if (buf && len > 0)
			buf[0] = '\0';
		return rc;
	}
	if (buf && len > 0) {
		size_t n = 0;
		while (n + 1 < len && n < sizeof(mode.info) && mode.info[n] != '\0') {
			buf[n] = mode.info[n];
			n++;
		}
		buf[n] = '\0';
	}
	return 0;
}

/* Helper: extract multi-segment mbuf chain from a validated CN10K RX CQE (segs 1..6 across w8..w15).
 * Returns head mbuf, or NULL if seg1_addr == 0 or segs == 0.
 * If `check_vis != 0`, uses `ldar` on w10..w15 and counts any transient zero segment address.
 */
static inline struct rte_mbuf *
dpdk_sys_cn10k_extract_mbuf(const uint64_t *cq, uint64_t mbuf_init, uint64_t data_off,
			    uint64_t w1, uint64_t w2, uint64_t w8, uint64_t w9,
			    struct dpdk_sys_cqe_peek_stats *st, int *seg_zero_flag)
{
	uint16_t pkt_len = (uint16_t)(w2 & 0xFFFFu) + 1;
	uint8_t nb_segs = (uint8_t)((w8 >> 48) & 0x3u);
	uint8_t desc_sizem1 = (uint8_t)((w1 >> 12) & 0x1Fu);

	if (unlikely(nb_segs == 0 || w9 == 0)) {
		if (seg_zero_flag)
			*seg_zero_flag = 1;
		return NULL;
	}

	struct rte_mbuf *head = (struct rte_mbuf *)(uintptr_t)(w9 - data_off);
	*(uint64_t *)&head->rearm_data = mbuf_init;
	head->ol_flags = 0;
	head->packet_type = 0;
	head->pkt_len = pkt_len;
	head->next = NULL;

	if (likely(nb_segs == 1 && desc_sizem1 == 0)) {
		head->data_len = pkt_len;
		return head;
	}

	/* Multi-segment path: exact match to marvell-dpdk cn10k_rx.h nix_cqe_xtract_mseg */
	uint64_t sg = w8;
	head->data_len = (uint16_t)(sg & 0xFFFFu);
	head->nb_segs = nb_segs;
	uint64_t later_skip = (uint64_t)((uintptr_t)head->buf_addr - (uintptr_t)head);
	uint64_t later_rearm = mbuf_init & ~0xFFFFULL;

	const uint64_t *eol = (cq + 8) + (((uint64_t)desc_sizem1 + 1ULL) << 1);
	if (eol > cq + 16)
		eol = cq + 16;

	sg >>= 16;
	const uint64_t *iova_list = cq + 10; /* Skip w8 (sg1) and w9 (seg1_addr) */
	uint8_t rem = nb_segs - 1;
	struct rte_mbuf *cur = head;
	uint16_t total_segs = nb_segs;

	while (rem > 0 && iova_list < eol) {
		uint64_t seg_iova;
		asm volatile("ldar %0, [%1]" : "=r"(seg_iova) : "r"(iova_list) : "memory");
		if (unlikely(seg_iova == 0)) {
			if (st)
				st->w10_15_zero_on_w9_hit++;
			/* Bounded spin in case w10..w15 trailed w9 */
			int spun = 0;
			while (seg_iova == 0 && spun < 32) {
				if (st)
					st->w10_15_wait_retries++;
				asm volatile("yield" ::: "memory");
				asm volatile("ldar %0, [%1]" : "=r"(seg_iova) : "r"(iova_list) : "memory");
				spun++;
			}
			if (seg_iova == 0) {
				/* Abort cleanly: unlink partial chain, caller falls back to LDADDA */
				cur->next = NULL;
				if (seg_zero_flag)
					*seg_zero_flag = 1;
				return NULL;
			}
		}
		struct rte_mbuf *nxt = (struct rte_mbuf *)(uintptr_t)(seg_iova - later_skip);
		cur->next = nxt;
		cur = nxt;
		*(uint64_t *)&cur->rearm_data = later_rearm;
		cur->ol_flags = 0;
		cur->packet_type = 0;
		cur->data_len = (uint16_t)(sg & 0xFFFFu);
		cur->next = NULL;

		sg >>= 16;
		rem--;
		iova_list++;

		if (rem == 0 && (iova_list + 1) < eol) {
			uint64_t sg2;
			asm volatile("ldar %0, [%1]" : "=r"(sg2) : "r"(iova_list) : "memory");
			uint8_t n2 = (uint8_t)((sg2 >> 48) & 0x3u);
			if (n2 == 0) {
				if (st)
					st->w10_15_zero_on_w9_hit++;
				int spun = 0;
				while (n2 == 0 && spun < 32) {
					if (st)
						st->w10_15_wait_retries++;
					asm volatile("yield" ::: "memory");
					asm volatile("ldar %0, [%1]" : "=r"(sg2) : "r"(iova_list) : "memory");
					n2 = (uint8_t)((sg2 >> 48) & 0x3u);
					spun++;
				}
				if (n2 == 0) {
					cur->next = NULL;
					if (seg_zero_flag)
						*seg_zero_flag = 1;
					return NULL;
				}
			}
			sg = sg2;
			rem = n2;
			total_segs += n2;
			head->nb_segs = total_segs;
			iova_list++;
		}
	}

	if (st) {
		st->mseg_pkts++;
		st->mseg_total_segs += total_segs;
	}
	return head;
}

/* MRV-161 `--cqe-peek` upgraded with multi-seg support + full 128 B clear so apples-to-apples
 * comparisons against `--cqe-direct-safe` hold on multi-seg too.
 */
static inline uint16_t
dpdk_sys_cn10k_rx_burst_cqe_peek(uint16_t port_id, uint16_t queue_id,
				 struct rte_mbuf **rx_pkts, uint16_t pkts,
				 struct dpdk_sys_cqe_peek_stats *st, int diag)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	const uintptr_t desc = rxq->desc;
	const uint32_t qmask = rxq->qmask;
	uint32_t head = rxq->head;
	uint32_t available = rxq->available;

	if (st)
		st->calls++;

	if (available == 0) {
		const uint64_t *cqe = (const uint64_t *)(desc + ((uintptr_t)head << 7));
		uint64_t w0;
		asm volatile("ldar %0, [%1]" : "=r"(w0) : "r"(cqe) : "memory");
		uint64_t ctype = w0 >> 60;
		if (ctype == 0) {
			if (st)
				st->peek_empty++;
			return 0;
		}
		if (st) {
			st->peek_hit++;
			if (diag) {
				st->cqe_type_hist[ctype & 0xf]++;
				uint64_t w9_pre, w2_pre;
				asm volatile("ldar %0, [%1]" : "=r"(w9_pre) : "r"(cqe + 9) : "memory");
				asm volatile("ldar %0, [%1]" : "=r"(w2_pre) : "r"(cqe + 2) : "memory");
				if (w9_pre == 0)
					st->w9_zero_on_w0_hit++;
				if ((w2_pre & 0xffffu) == 0)
					st->w2_zero_on_w0_hit++;
			}
		}
	}

	const uint64_t wdata = rxq->wdata;
	if (available < pkts) {
		int need_ldadda = (available == 0);
		if (!need_ldadda) {
			const uint64_t *next_cqe =
				(const uint64_t *)(desc + ((uintptr_t)((head + available) & qmask) << 7));
			uint64_t nw0;
			asm volatile("ldar %0, [%1]" : "=r"(nw0) : "r"(next_cqe) : "memory");
			need_ldadda = ((nw0 >> 60) != 0);
		}
		if (need_ldadda) {
			uint64_t tl0 = 0;
			if (diag && st)
				asm volatile("dmb ish\nisb\nmrs %0, cntvct_el0" : "=r"(tl0) :: "memory");
			uint64_t reg = dpdk_sys_ldadda_cq_status(rxq);
			if (st) {
				st->ldadda_calls++;
				if (diag) {
					uint64_t tl1;
					asm volatile("dmb ish\nisb\nmrs %0, cntvct_el0" : "=r"(tl1) :: "memory");
					st->ldadda_ticks_total += (tl1 - tl0);
				}
			}
			if ((reg & (1ULL << 63)) || (reg & (1ULL << 46))) {
				if (st) {
					if (reg & (1ULL << 46)) st->cq_err_seen++;
					if (reg & (1ULL << 63)) st->op_err_seen++;
					st->fatal_cq_err = 1;
				}
				return 0;
			}
			uint64_t tail = reg & 0xFFFFFu;
			uint64_t hw_head = (reg >> 20) & 0xFFFFFu;
			available = (tail < hw_head) ? (uint32_t)(tail - hw_head + qmask + 1)
						     : (uint32_t)(tail - hw_head);
			rxq->available = available;
			if (available == 0) {
				if (st)
					st->peek_hit_ldadda_zero++;
				return 0;
			}
		}
	}

	uint16_t nb_pkts = (pkts < available) ? pkts : (uint16_t)available;
	const uint64_t mbuf_init = rxq->mbuf_initializer;
	const uint64_t data_off = rxq->data_off;
	uint16_t out_pkts = 0;

	for (uint16_t i = 0; i < nb_pkts; i++) {
		uint64_t *cq = (uint64_t *)(desc + ((uintptr_t)head << 7));
		if (i + 2 < nb_pkts) {
			__builtin_prefetch(
				(const void *)(desc + ((uintptr_t)((head + 2) & qmask) << 7)), 0, 0);
		}
		uint64_t w0 = cq[0];
		uint64_t ctype = w0 >> 60;
		uint64_t w1 = cq[1];
		uint64_t w2 = cq[2];
		uint64_t w8 = cq[8];
		uint64_t w9 = cq[9];
		if (unlikely(ctype != 1)) {
			/* Fail-stop on non-RX CQE: do NOT blindly clear/doorbell unknown type! */
			if (st) {
				st->non_rx_cqes++;
				st->fatal_cq_err = 2;
				st->last_err_w0 = w0;
				st->last_err_w1 = w1;
				st->last_err_w8 = w8;
				st->last_err_w9 = w9;
			}
			nb_pkts = i;
			break;
		}
		if (likely(w9 != 0)) {
			int seg_zero = 0;
			struct rte_mbuf *m = dpdk_sys_cn10k_extract_mbuf(
				cq, mbuf_init, data_off, w1, w2, w8, w9, st, &seg_zero);
			if (unlikely(!m || seg_zero)) {
				if (st)
					st->fatal_cq_err = 3;
				nb_pkts = i;
				break;
			}
			rx_pkts[out_pkts++] = m;
			__builtin_prefetch(m, 1, 3);
		} else if (st) {
			st->zero_seg_err_cqes++;
		}
		dpdk_sys_zero_cqe_full(cq);
		head = (head + 1) & qmask;
	}

	if (nb_pkts > 0) {
		asm volatile("dmb oshst" ::: "memory");
		rxq->head = head;
		rxq->available = available - nb_pkts;
		*(volatile uint64_t *)rxq->cq_door = wdata | nb_pkts;
	}
	if (st)
		st->pkts_popped += out_pkts;
	return out_pkts;
}

/* MRV-161 NAIVE `--cqe-direct` (kept verbatim for falsifiable reproduction of B1/B2/B4 hazards:
 * single-seg only, clears only cq[0]/cq[9], `if (buff == 0) break;` with no LDADDA fallback).
 */
static inline uint16_t
dpdk_sys_cn10k_rx_burst_cqe_direct(uint16_t port_id, uint16_t queue_id,
				   struct rte_mbuf **rx_pkts, uint16_t pkts,
				   struct dpdk_sys_cqe_peek_stats *st)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	const uintptr_t desc = rxq->desc;
	const uint32_t qmask = rxq->qmask;
	const uint64_t mbuf_init = rxq->mbuf_initializer;
	const uint64_t data_off = rxq->data_off;
	uint32_t head = rxq->head;
	uint16_t packets = 0;

	if (st)
		st->calls++;

	while (packets < pkts) {
		uint64_t *cq = (uint64_t *)(desc + ((uintptr_t)head << 7));
		uint64_t w0;
		asm volatile("ldar %0, [%1]" : "=r"(w0) : "r"(cq) : "memory");
		uint64_t ctype = w0 >> 60;
		if (ctype == 0) {
			if (packets == 0 && st)
				st->peek_empty++;
			break;
		}
		uint64_t buff;
		asm volatile("ldar %0, [%1]" : "=r"(buff) : "r"(cq + 9) : "memory");
		if (buff == 0) {
			if (st)
				st->w9_wait_retries++;
			break;
		}
		if (st)
			st->cqe_type_hist[ctype & 0xf]++;
		uint16_t len = *(const volatile uint16_t *)((const uint8_t *)cq + 16) + 1;
		struct rte_mbuf *m = (struct rte_mbuf *)(uintptr_t)(buff - data_off);

		*(uint64_t *)&m->rearm_data = mbuf_init;
		m->ol_flags = 0;
		m->packet_type = 0;
		m->pkt_len = len;
		m->data_len = len;
		rx_pkts[packets++] = m;
		__builtin_prefetch(m, 1, 3);

		cq[0] = 0;
		cq[9] = 0;
		head = (head + 1) & qmask;
	}

	if (packets > 0) {
		asm volatile("dmb oshst" ::: "memory");
		rxq->head = head;
		rxq->available = 0;
		*(volatile uint64_t *)rxq->cq_door = rxq->wdata | packets;
		if (st) {
			st->peek_hit++;
			st->pkts_popped += packets;
		}
	}
	return packets;
}

/* MRV-170 HARDENED `--cqe-direct-safe`:
 * Flags:
 *   bit 0 (0x1): full 128 B CQE clear (`dpdk_sys_zero_cqe_full`) instead of minimal clear
 *   bit 1 (0x2): drop & free error packets (`errlev/errcode != 0`) internally instead of passing up
 * `watchdog_interval`: if > 0, issue 1 LDADDA health check before polling once every N popped pkts
 *                      to guarantee bounded detection of CQ_ERR / OP_ERR / head desync.
 */
static inline uint16_t
dpdk_sys_cn10k_rx_burst_cqe_direct_safe(uint16_t port_id, uint16_t queue_id,
					struct rte_mbuf **rx_pkts, uint16_t pkts,
					struct dpdk_sys_cqe_peek_stats *st,
					uint32_t flags, uint64_t watchdog_interval)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	const uintptr_t desc = rxq->desc;
	const uint32_t qmask = rxq->qmask;
	const uint64_t mbuf_init = rxq->mbuf_initializer;
	const uint64_t data_off = rxq->data_off;
	const int full_clear = (flags & 1u) != 0;
	const int drop_err = (flags & 2u) != 0;
	uint32_t head = rxq->head;
	uint16_t packets = 0;
	uint16_t consumed = 0;

	if (st) {
		st->calls++;
		/* Periodic low-frequency CQ_OP_STATUS watchdog BEFORE polling:
		 * previous cq_door has already been issued, so hw_head == rxq->head.
		 */
		if (unlikely(watchdog_interval > 0 && st->pkts_since_watchdog >= watchdog_interval)) {
			st->pkts_since_watchdog = 0;
			uint64_t reg = dpdk_sys_ldadda_cq_status(rxq);
			st->watchdog_ldadda++;
			if (unlikely(reg & (1ULL << 46))) {
				st->cq_err_seen++;
				st->fatal_cq_err = 1;
				return 0;
			}
			if (unlikely(reg & (1ULL << 63))) {
				st->op_err_seen++;
				st->fatal_cq_err = 1;
				return 0;
			}
			uint32_t hw_head = (uint32_t)((reg >> 20) & 0xFFFFFu);
			if (unlikely(hw_head != head)) {
				st->watchdog_head_mismatch++;
				st->fatal_cq_err = 1;
				return 0;
			}
		}
	}

	while (packets < pkts) {
		uint64_t *cq = (uint64_t *)(desc + ((uintptr_t)head << 7));
		uint64_t w0;
		asm volatile("ldar %0, [%1]" : "=r"(w0) : "r"(cq) : "memory");
		uint64_t ctype = w0 >> 60;
		if (ctype == 0) {
			if (consumed == 0 && st)
				st->peek_empty++;
			break;
		}

		/* Fast path: healthy single- or multi-seg NIX_XQE_TYPE_RX (1) */
		uint64_t w9 = 0;
		if (likely(ctype == 1)) {
			asm volatile("ldar %0, [%1]" : "=r"(w9) : "r"(cq + 9) : "memory");
		}

		uint64_t w1 = *(const volatile uint64_t *)(cq + 1);
		uint64_t w2 = *(const volatile uint64_t *)(cq + 2);
		uint64_t w8 = *(const volatile uint64_t *)(cq + 8);
		uint64_t err_bits = (w1 >> 20) & 0xFFFULL; /* errlev:4 | errcode:8 */
		uint64_t segs1 = (w8 >> 48) & 0x3ULL;

		if (likely(ctype == 1 && w9 != 0 && err_bits == 0 && segs1 != 0)) {
			if (st)
				st->cqe_type_hist[1]++;
			uint64_t desc_sizem1 = (w1 >> 12) & 0x1FULL;
			if (likely(segs1 == 1 && desc_sizem1 == 0)) {
				uint16_t len = (uint16_t)(w2 & 0xFFFFu) + 1;
				struct rte_mbuf *m = (struct rte_mbuf *)(uintptr_t)(w9 - data_off);
				*(uint64_t *)&m->rearm_data = mbuf_init;
				m->ol_flags = 0;
				m->packet_type = 0;
				m->pkt_len = len;
				m->data_len = len;
				m->next = NULL;
				rx_pkts[packets++] = m;
				__builtin_prefetch(m, 1, 3);
				if (full_clear) {
					dpdk_sys_zero_cqe_full(cq);
				} else {
					cq[0] = 0;
					cq[9] = 0;
				}
				head = (head + 1) & qmask;
				consumed++;
				continue;
			} else {
				/* Multi-segment healthy RX (segs 2..6 across w8..w15) */
				int seg_zero = 0;
				struct rte_mbuf *m = dpdk_sys_cn10k_extract_mbuf(
					cq, mbuf_init, data_off, w1, w2, w8, w9, st, &seg_zero);
				if (likely(m != NULL && !seg_zero)) {
					rx_pkts[packets++] = m;
					__builtin_prefetch(m, 1, 3);
					dpdk_sys_zero_cqe_full(cq);
					head = (head + 1) & qmask;
					consumed++;
					continue;
				}
				/* If a later segment pointer was still 0 after bounded spin, fall
				 * through to authoritative LDADDA fallback below!
				 */
			}
		}

		/* ---------------- Slow / Anomalous Path ----------------
		 * Reached ONLY when:
		 *   - ctype != 1 (non-RX CQE such as SEND / IPSEC / VWQE)
		 *   - w9 == 0 (either Line 1 trailed Line 0 OR real 0-segment error CQE)
		 *   - errlev/errcode != 0 (bad FCS/L2/L3/L4/MEMOUT/BUFS_OFLOW)
		 *   - segs1 == 0 or multi-seg pointer still 0 after spin
		 */
		if (ctype == 1 && err_bits == 0 && w9 == 0) {
			/* Bounded spin in case Line 1 simply trailed Line 0 by a few ns */
			if (st)
				st->w9_zero_on_w0_hit++;
			for (int sp = 0; sp < 32; sp++) {
				if (st)
					st->w9_wait_retries++;
				asm volatile("yield" ::: "memory");
				asm volatile("ldar %0, [%1]" : "=r"(w9) : "r"(cq + 9) : "memory");
				if (w9 != 0)
					break;
			}
			if (w9 != 0) {
				/* Line 1 arrived within bounded spin; re-run iteration! */
				continue;
			}
		}

		/* First flush any healthy packets already popped before issuing LDADDA */
		if (consumed > 0) {
			asm volatile("dmb oshst" ::: "memory");
			rxq->head = head;
			rxq->available = 0;
			*(volatile uint64_t *)rxq->cq_door = rxq->wdata | consumed;
			if (st)
				st->pkts_since_watchdog += consumed;
			consumed = 0;
		}

		/* Authoritative LDADDA NIX_LF_CQ_OP_STATUS serialization fallback */
		uint64_t reg = dpdk_sys_ldadda_cq_status(rxq);
		if (st)
			st->fallback_ldadda++;

		if (unlikely(reg & (1ULL << 46))) {
			if (st) {
				st->cq_err_seen++;
				st->fatal_cq_err = 1;
				if (packets > 0) st->peek_hit++;
				st->pkts_popped += packets;
			}
			return packets;
		}
		if (unlikely(reg & (1ULL << 63))) {
			if (st) {
				st->op_err_seen++;
				st->fatal_cq_err = 1;
				if (packets > 0) st->peek_hit++;
				st->pkts_popped += packets;
			}
			return packets;
		}

		uint32_t hw_tail = (uint32_t)(reg & 0xFFFFFu);
		uint32_t hw_head = (uint32_t)((reg >> 20) & 0xFFFFFu);
		uint32_t hw_avail = (hw_tail < hw_head) ? (hw_tail - hw_head + qmask + 1)
							: (hw_tail - hw_head);
		if (hw_avail == 0) {
			/* CQE not yet committed to hw_tail (or synthetic test on stopped queue) */
			if (st) {
				st->w0_ahead_of_tail++;
				if (packets > 0) st->peek_hit++;
				st->pkts_popped += packets;
			}
			return packets;
		}

		/* Hardware has committed this slot; re-read all words with acquire semantics */
		asm volatile("ldar %0, [%1]" : "=r"(w0) : "r"(cq) : "memory");
		asm volatile("ldar %0, [%1]" : "=r"(w1) : "r"(cq + 1) : "memory");
		asm volatile("ldar %0, [%1]" : "=r"(w2) : "r"(cq + 2) : "memory");
		asm volatile("ldar %0, [%1]" : "=r"(w8) : "r"(cq + 8) : "memory");
		asm volatile("ldar %0, [%1]" : "=r"(w9) : "r"(cq + 9) : "memory");
		ctype = w0 >> 60;
		err_bits = (w1 >> 20) & 0xFFFULL;
		segs1 = (w8 >> 48) & 0x3ULL;

		if (st) {
			st->cqe_type_hist[ctype & 0xf]++;
			st->last_err_w0 = w0;
			st->last_err_w1 = w1;
			st->last_err_w8 = w8;
			st->last_err_w9 = w9;
		}

		if (ctype != 1) {
			/* Fail-stop on unknown/non-RX CQE: NEVER blindly clear/doorbell!
			 * Caller must fall back to stock rte_eth_rx_burst() or abort queue
			 * so type-specific resource ownership (IPsec/VWQE/SEND) is preserved.
			 */
			if (st) {
				st->non_rx_cqes++;
				st->fatal_cq_err = 2;
				if (packets > 0) st->peek_hit++;
				st->pkts_popped += packets;
			}
			return packets;
		} else if (segs1 == 0 || w9 == 0) {
			/* Zero-segment RX error CQE (0 NPA buffers attached):
			 * safe to consume without dereferencing buff - data_off!
			 */
			if (st) {
				st->err_rx_cqes++;
				st->zero_seg_err_cqes++;
			}
		} else {
			/* Error RX CQE WITH valid mbuf segments (e.g. OL3_LEN / OL4_LEN / OL4_CHK / RE_FCS):
			 * extract ALL segments so we NEVER leak NPA buffers!
			 */
			if (err_bits != 0 && st)
				st->err_rx_cqes++;
			int seg_zero = 0;
			struct rte_mbuf *m = dpdk_sys_cn10k_extract_mbuf(
				cq, mbuf_init, data_off, w1, w2, w8, w9, st, &seg_zero);
			if (unlikely(!m || seg_zero)) {
				/* Fail-stop on partial/NULL segment extraction for segs1>0:
				 * NEVER clear or ring cq_door, so attached NPA buffers are not leaked!
				 */
				if (st) {
					st->fatal_cq_err = 3;
					if (packets > 0) st->peek_hit++;
					st->pkts_popped += packets;
				}
				return packets;
			}
			if (err_bits != 0 && drop_err) {
				rte_pktmbuf_free(m);
				if (st)
					st->err_pkts_freed++;
			} else {
				if (err_bits != 0)
					m->ol_flags |= RTE_MBUF_F_RX_L4_CKSUM_BAD;
				rx_pkts[packets++] = m;
			}
		}

		/* Clear full 128 B CQE, advance head by 1, ring cq_door immediately */
		dpdk_sys_zero_cqe_full(cq);
		asm volatile("dmb oshst" ::: "memory");
		head = (head + 1) & qmask;
		rxq->head = head;
		rxq->available = 0;
		*(volatile uint64_t *)rxq->cq_door = rxq->wdata | 1ULL;
		if (st)
			st->pkts_since_watchdog++;
	}

	if (consumed > 0) {
		asm volatile("dmb oshst" ::: "memory");
		rxq->head = head;
		rxq->available = 0;
		*(volatile uint64_t *)rxq->cq_door = rxq->wdata | consumed;
		if (st)
			st->pkts_since_watchdog += consumed;
	}
	if (st && packets > 0) {
		st->peek_hit++;
		st->pkts_popped += packets;
	}
	return packets;
}

/* Bare empty-poll microbenchmark of forced w0+w9 ldar reads and full 128 B clear cost. */
static inline uint64_t
dpdk_sys_cn10k_cqe_peek_w0_w9_bench(uint16_t port_id, uint16_t queue_id, uint64_t iters)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	const uint64_t *cq = (const uint64_t *)(rxq->desc + ((uintptr_t)rxq->head << 7));
	uint64_t nz = 0;
	for (uint64_t i = 0; i < iters; i++) {
		uint64_t w0, w9;
		asm volatile("ldar %0, [%1]" : "=r"(w0) : "r"(cq) : "memory");
		asm volatile("ldar %0, [%1]" : "=r"(w9) : "r"(cq + 9) : "memory");
		if ((w0 >> 60) != 0 || w9 != 0)
			nz++;
	}
	return nz;
}

/* Microbenchmark: 2-word clear vs full 128 B clear on an idle CQE slot (never writes cq_door). */
static inline void
dpdk_sys_cn10k_cqe_clear_bench(uint16_t port_id, uint16_t queue_id, uint64_t iters, int full)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	uint64_t *cq = (uint64_t *)(rxq->desc + ((uintptr_t)rxq->head << 7));
	for (uint64_t i = 0; i < iters; i++) {
		if (full) {
			dpdk_sys_zero_cqe_full(cq);
		} else {
			cq[0] = 0;
			cq[9] = 0;
			asm volatile("" ::: "memory");
		}
		asm volatile("dmb oshst" ::: "memory");
	}
}

/* Sync DPDK's internal rxq->head and rxq->available after a raw CQE polling loop. */
static inline int
dpdk_sys_cn10k_rxq_set_head_avail(uint16_t port_id, uint16_t queue_id,
				  uint32_t head, uint32_t available)
{
	struct dpdk_sys_cn10k_rxq *rxq =
		(struct dpdk_sys_cn10k_rxq *)rte_eth_fp_ops[port_id].rxq.data[queue_id];
	if (!rxq)
		return -1;
	rxq->head = head & rxq->qmask;
	rxq->available = available;
	return 0;
}

/* Direct CN10K NPA_LF_AURA_BATCH_FREE0 via hardware LMTST STEORL (up to 15 ptrs/line,
 * 16 lines = 240 ptrs per STEORL, fabs = 1, matching marvell-dpdk roc_npa.h:496-589).
 */
static inline void
dpdk_sys_cn10k_npa_batch_free_lmt(uint64_t aura_handle, uint64_t lmt_base, uint16_t lmt_id,
				  const uint64_t *ptrs, uint16_t n)
{
	if (n == 0 || aura_handle == 0 || lmt_base == 0)
		return;
	const uint64_t aura_id = aura_handle & 0xFFFFULL;
	const uint64_t aura_base = aura_handle & ~0xFFFFULL;
	const uint64_t free_addr = aura_base + 0x400ULL; /* NPA_LF_AURA_BATCH_FREE0 */
	const uint64_t free0_full = aura_id | (1ULL << 63) | (3ULL << 32); /* fabs=1, count_eot=1 */

	uint16_t rem = n;
	const uint64_t *src = ptrs;
	while (rem > 0) {
		uint16_t chunk = (rem > 240u) ? 240u : rem;
		uint16_t lnum = 0;
		uint64_t send_data = (uint64_t)lmt_id;
		uint64_t tar_addr = free_addr;
		uint64_t *lbase = (uint64_t *)((uintptr_t)lmt_base + ((uint64_t)lmt_id << 7));

		uint16_t left = chunk;
		while (left > 0) {
			uint16_t k = (left >= 15u) ? 15u : left;
			uint64_t *line = lbase + ((uint64_t)lnum << 4);
			line[0] = (k == 15u)
				? free0_full
				: (aura_id | (1ULL << 63) | ((uint64_t)(k & 3u) << 32));
			for (uint16_t j = 0; j < k; j++)
				line[j + 1u] = src[j];
			uint64_t dw_m1 = (uint64_t)(k >> 1);
			if (lnum == 0) {
				tar_addr = free_addr | (dw_m1 << 4);
			} else {
				send_data |= dw_m1 << (19u + 3u * (lnum - 1u));
			}
			src += k;
			left -= k;
			lnum++;
		}
		send_data |= (uint64_t)(lnum - 1u) << 12;
		asm volatile(
			".arch_extension lse\n\t"
			"steorl %x[d], [%[rs]]\n\t"
			"dsb st"
			:
			: [d] "r"(send_data), [rs] "r"(tar_addr)
			: "memory");
		rem -= chunk;
	}
}
#else
static inline int dpdk_sys_cn10k_rx_drop_re_set(uint16_t p, int e) { (void)p; (void)e; return -1; }
static inline int dpdk_sys_cn10k_rxq_inspect(uint16_t p, uint16_t q, struct dpdk_sys_cn10k_rxq_info *o) { (void)p; (void)q; (void)o; return -1; }
static inline int dpdk_sys_cn10k_cq_oracle_check(uint16_t p, uint16_t q, struct dpdk_sys_cq_oracle *o) { (void)p; (void)q; (void)o; return -1; }
static inline int dpdk_sys_cn10k_cqe_direct_sync(uint16_t p, uint16_t q, struct dpdk_sys_cq_oracle *o) { (void)p; (void)q; (void)o; return -1; }
static inline int dpdk_sys_cn10k_cq_read_slot(uint16_t p, uint16_t q, uint32_t s, uint64_t o[16]) { (void)p; (void)q; (void)s; (void)o; return -1; }
static inline int dpdk_sys_cn10k_cq_write_slot(uint16_t p, uint16_t q, uint32_t s, const uint64_t w[16]) { (void)p; (void)q; (void)s; (void)w; return -1; }
static inline uint64_t dpdk_sys_cn10k_cq_trigger_door_err(uint16_t p, uint16_t q) { (void)p; (void)q; return 0; }
static inline int dpdk_sys_eth_rx_burst_mode_str(uint16_t p, uint16_t q, char *b, size_t l) { (void)p; (void)q; if (b && l) b[0] = 0; return -1; }
static inline uint16_t dpdk_sys_cn10k_rx_burst_cqe_peek(uint16_t p, uint16_t q, struct rte_mbuf **r, uint16_t k, struct dpdk_sys_cqe_peek_stats *s, int d) { (void)p;(void)q;(void)r;(void)k;(void)s;(void)d; return 0; }
static inline uint16_t dpdk_sys_cn10k_rx_burst_cqe_direct(uint16_t p, uint16_t q, struct rte_mbuf **r, uint16_t k, struct dpdk_sys_cqe_peek_stats *s) { (void)p;(void)q;(void)r;(void)k;(void)s; return 0; }
static inline uint16_t dpdk_sys_cn10k_rx_burst_cqe_direct_safe(uint16_t p, uint16_t q, struct rte_mbuf **r, uint16_t k, struct dpdk_sys_cqe_peek_stats *s, uint32_t f, uint64_t w) { (void)p;(void)q;(void)r;(void)k;(void)s;(void)f;(void)w; return 0; }
static inline uint64_t dpdk_sys_cn10k_cqe_peek_w0_w9_bench(uint16_t p, uint16_t q, uint64_t i) { (void)p;(void)q;(void)i; return 0; }
static inline void dpdk_sys_cn10k_cqe_clear_bench(uint16_t p, uint16_t q, uint64_t i, int f) { (void)p;(void)q;(void)i;(void)f; }
static inline int dpdk_sys_cn10k_rxq_set_head_avail(uint16_t p, uint16_t q, uint32_t h, uint32_t a) { (void)p;(void)q;(void)h;(void)a; return -1; }
static inline void dpdk_sys_cn10k_npa_batch_free_lmt(uint64_t a, uint64_t b, uint16_t l, const uint64_t *p, uint16_t n) { (void)a;(void)b;(void)l;(void)p;(void)n; }
#endif
/* ---------------------------------------------------------------------------
 * MRV-265: CN106 NIX0 raw LMTST (scalar / vec4 / 2-seg zero-copy df=1 LDD /
 * MT_LOCKFREE split prep+STEORL) and CN106 native RVU_SSO hardware ordering
 * helpers (upstream-first, zero modifications to marvell-dpdk).
 *
 * Struct prefixes verified byte-for-byte against:
 *   - `marvell-dpdk/drivers/net/cnxk/cn10k_rxtx.h:48-68` (`struct cn10k_eth_txq`)
 *   - `marvell-dpdk/drivers/event/cnxk/cn10k_eventdev.h:11-32` (`struct cn10k_sso_hws`)
 * --------------------------------------------------------------------------- */
struct dpdk_sys_cn10k_txq_info {
	uint64_t send_hdr_w0;
	uint64_t fc_mem_addr;
	uint64_t lmt_base;
	uint64_t io_addr;
	uint16_t sqes_per_sqb_log2;
	int16_t nb_sqb_bufs_adj;
	uint8_t flag;
};

struct dpdk_sys_lmt_prepared {
	uint64_t steor_data;
	uint64_t steor_pa;
	uint16_t pkts;
};

#ifdef __aarch64__
struct dpdk_sys_cn10k_txq_prefix {
	uint64_t send_hdr_w0;
	int64_t fc_cache_pkts;
	volatile uint64_t *fc_mem;
	uintptr_t lmt_base;
	uint64_t io_addr;
	uint16_t sqes_per_sqb_log2;
	int16_t nb_sqb_bufs_adj;
	uint8_t flag;
};

static inline int
dpdk_sys_cn10k_txq_inspect(uint16_t port_id, uint16_t queue_id,
			   struct dpdk_sys_cn10k_txq_info *out)
{
	struct rte_eth_fp_ops *p = &rte_eth_fp_ops[port_id];
	struct dpdk_sys_cn10k_txq_prefix *txq =
		(struct dpdk_sys_cn10k_txq_prefix *)p->txq.data[queue_id];
	if (!txq || !out)
		return -1;
	out->send_hdr_w0 = txq->send_hdr_w0;
	out->fc_mem_addr = (uint64_t)(uintptr_t)txq->fc_mem;
	out->lmt_base = (uint64_t)txq->lmt_base;
	out->io_addr = txq->io_addr;
	out->sqes_per_sqb_log2 = txq->sqes_per_sqb_log2;
	out->nb_sqb_bufs_adj = txq->nb_sqb_bufs_adj;
	out->flag = txq->flag;
	return 0;
}

static inline int64_t
dpdk_sys_cn10k_tx_fc_avail(const struct dpdk_sys_cn10k_txq_info *info)
{
	const volatile uint64_t *fc_mem = (const volatile uint64_t *)(uintptr_t)info->fc_mem_addr;
	int64_t used = (int64_t)__atomic_load_n(fc_mem, __ATOMIC_RELAXED);
	int64_t avail = (int64_t)info->nb_sqb_bufs_adj - used;
	return (avail << info->sqes_per_sqb_log2) - avail;
}
static inline uint64_t
dpdk_sys_cn10k_tx_fc_used_sqbs(const struct dpdk_sys_cn10k_txq_info *info)
{
	const volatile uint64_t *fc_mem = (const volatile uint64_t *)(uintptr_t)info->fc_mem_addr;
	return __atomic_load_n(fc_mem, __ATOMIC_RELAXED);
}

static inline void
dpdk_sys_cn10k_lmt_steorl(uint64_t data, uint64_t pa)
{
	asm volatile(
		".arch_extension lse\n\t"
		"steorl %x[d], [%[rs]]"
		:
		: [d] "r"(data), [rs] "r"(pa)
		: "memory");
}

static inline struct dpdk_sys_lmt_prepared
dpdk_sys_cn10k_prep_scalar_df1(const struct dpdk_sys_cn10k_txq_info *info,
			       uint16_t lmt_id, const uint64_t *iovas,
			       const uint16_t *lens, uint16_t n)
{
	struct dpdk_sys_lmt_prepared prep = { 0, 0, 0 };
	if (n == 0)
		return prep;
	if (n > 16)
		n = 16;
	const uint64_t hdr_base = (info->send_hdr_w0 & 0xFFFFF0FFFFF00000ULL) |
				  (1ULL << 40) |
				  (1ULL << 19);
	const uint64_t sg_base = (4ULL << 60) |
				 (1ULL << 48);
	uintptr_t lbase = (uintptr_t)info->lmt_base + ((uint64_t)lmt_id << 7);
	for (uint16_t i = 0; i < n; i++) {
		volatile uint64_t *line = (volatile uint64_t *)(lbase + ((uint64_t)i << 7));
		uint64_t len = (uint64_t)lens[i];
		line[0] = hdr_base | len;
		line[1] = 0;
		line[2] = sg_base | len;
		line[3] = iovas[i];
	}
	uint64_t data = ((uint64_t)(n - 1) << 12) | (uint64_t)lmt_id;
	for (uint16_t i = 1; i < n; i++) {
		data |= 1ULL << (19 + 3 * (i - 1));
	}
	prep.steor_data = data;
	prep.steor_pa = info->io_addr | (1ULL << 4);
	prep.pkts = n;
	return prep;
}

static inline struct dpdk_sys_lmt_prepared
dpdk_sys_cn10k_prep_vec4_df1(const struct dpdk_sys_cn10k_txq_info *info,
			     uint16_t lmt_id, const uint64_t *iovas,
			     const uint16_t *lens, uint16_t n)
{
	struct dpdk_sys_lmt_prepared prep = { 0, 0, 0 };
	if (n == 0)
		return prep;
	if (n > 64)
		n = 64;
	const uint64_t hdr_base = (info->send_hdr_w0 & 0xFFFFF0FFFFF00000ULL) |
				  (1ULL << 40) | (1ULL << 19);
	const uint64_t sg_base = (4ULL << 60) | (1ULL << 48);
	uintptr_t lbase = (uintptr_t)info->lmt_base + ((uint64_t)lmt_id << 7);

	uint16_t lnum = 0;
	uint16_t idx = 0;
	uint64_t data = (uint64_t)lmt_id;
	uint64_t pa = info->io_addr;

	while (idx < n) {
		uint16_t chunk = (n - idx) >= 4 ? 4 : (n - idx);
		volatile uint64_t *line = (volatile uint64_t *)(lbase + ((uint64_t)lnum << 7));
		for (uint16_t j = 0; j < chunk; j++) {
			uint64_t len = (uint64_t)lens[idx + j];
			line[j * 4 + 0] = hdr_base | len;
			line[j * 4 + 1] = 0;
			line[j * 4 + 2] = sg_base | len;
			line[j * 4 + 3] = iovas[idx + j];
		}
		uint64_t dw_m1 = (uint64_t)(chunk * 2 - 1);
		if (lnum == 0) {
			pa = info->io_addr | (dw_m1 << 4);
		} else {
			data |= dw_m1 << (19 + 3 * (lnum - 1));
		}
		idx += chunk;
		lnum++;
	}
	data |= (uint64_t)(lnum - 1) << 12;
	prep.steor_data = data;
	prep.steor_pa = pa;
	prep.pkts = n;
	return prep;
}

static inline struct dpdk_sys_lmt_prepared
dpdk_sys_cn10k_prep_sg2_df1(const struct dpdk_sys_cn10k_txq_info *info,
			    uint16_t lmt_id, const uint64_t *hdr_iovas,
			    const uint16_t *hdr_lens, const uint64_t *pay_iovas,
			    const uint16_t *pay_lens, uint16_t n)
{
	struct dpdk_sys_lmt_prepared prep = { 0, 0, 0 };
	if (n == 0)
		return prep;
	if (n > 32)
		n = 32;
	const uint64_t hdr_base = (info->send_hdr_w0 & 0xFFFFF0FFFFF00000ULL) |
				  (2ULL << 40) |
				  (1ULL << 19);
	const uint64_t sg_base = (4ULL << 60) |
				 (2ULL << 48);
	uintptr_t lbase = (uintptr_t)info->lmt_base + ((uint64_t)lmt_id << 7);

	uint16_t lnum = 0;
	uint16_t idx = 0;
	uint64_t data = (uint64_t)lmt_id;
	uint64_t pa = info->io_addr;

	while (idx < n) {
		uint16_t chunk = (n - idx) >= 2 ? 2 : 1;
		volatile uint64_t *line = (volatile uint64_t *)(lbase + ((uint64_t)lnum << 7));
		for (uint16_t j = 0; j < chunk; j++) {
			uint64_t hlen = (uint64_t)hdr_lens[idx + j];
			uint64_t plen = (uint64_t)pay_lens[idx + j];
			uint64_t off = (uint64_t)j * 6;
			line[off + 0] = hdr_base | (hlen + plen);
			line[off + 1] = 0;
			line[off + 2] = sg_base | hlen | (plen << 16);
			line[off + 3] = hdr_iovas[idx + j];
			line[off + 4] = pay_iovas[idx + j];
			line[off + 5] = 0;
		}
		uint64_t dw_m1 = (chunk == 2) ? 5ULL : 2ULL;
		if (lnum == 0) {
			pa = info->io_addr | (dw_m1 << 4);
		} else {
			data |= dw_m1 << (19 + 3 * (lnum - 1));
		}
		idx += chunk;
		lnum++;
	}
	data |= (uint64_t)(lnum - 1) << 12;
	prep.steor_data = data;
	prep.steor_pa = pa;
	prep.pkts = n;
	return prep;
}

static inline void
dpdk_sys_cn10k_fire_prepared(const struct dpdk_sys_lmt_prepared *prep)
{
	if (prep->pkts > 0) {
		dpdk_sys_cn10k_lmt_steorl(prep->steor_data, prep->steor_pa);
		asm volatile("dsb st" ::: "memory");
	}
}

static inline void
dpdk_sys_cn10k_dsb_st(void)
{
	asm volatile("dsb st" ::: "memory");
}

/* Write a complete 60 B L2 (64 B wire) frame directly into hardware LMT line
 * `lmt_id + line_idx` using `NIX_SEND_IMM_S` with `apad = 6` (`dw_m1 = 5`, 96 B SQE).
 */
static inline void
dpdk_sys_cn10k_lmt_write_imm60_apad6(const struct dpdk_sys_cn10k_txq_info *info,
				     uint16_t lmt_id, uint16_t line_idx,
				     const uint64_t hdr48[6],
				     uint64_t seq, uint64_t tag, uint16_t flow_id)
{
	volatile uint64_t *line = (volatile uint64_t *)((uintptr_t)info->lmt_base +
				  ((uint64_t)(lmt_id + line_idx) << 7));
	line[0] = (info->send_hdr_w0 & 0xFFFFF00000000000ULL) | (5ULL << 40) | (1ULL << 19) | 60ULL;
	line[1] = 0;
	line[2] = (3ULL << 60) | (6ULL << 16) | 60ULL;
	line[3] = hdr48[0];
	line[4] = hdr48[1];
	line[5] = hdr48[2];
	line[6] = hdr48[3];
	line[7] = hdr48[4];
	line[8] = hdr48[5];
	line[9] = seq;
	line[10] = tag;
	line[11] = (uint64_t)flow_id;
}

/* Write an arbitrary `l2_len` (`60..=104` B, wire `64..=108` B) frame directly
 * into hardware LMT line `lmt_id + line_idx` using `NIX_SEND_IMM_S` (`apad = 0`).
 * Returns `dw_m1` (`5` for 60 B, `7` for 104 B).
 */
static inline uint8_t
dpdk_sys_cn10k_lmt_write_imm_raw(const struct dpdk_sys_cn10k_txq_info *info,
				 uint16_t lmt_id, uint16_t line_idx,
				 const uint8_t *pkt, uint16_t l2_len)
{
	if (l2_len > 104)
		l2_len = 104;
	uint16_t dwords = (uint16_t)((24u + l2_len + 15u) >> 4);
	uint8_t dw_m1 = (uint8_t)(dwords - 1u);
	uint64_t *line = (uint64_t *)((uintptr_t)info->lmt_base +
			  ((uint64_t)(lmt_id + line_idx) << 7));
	line[0] = (info->send_hdr_w0 & 0xFFFFF00000000000ULL) |
		  ((uint64_t)dw_m1 << 40) | (1ULL << 19) | (uint64_t)l2_len;
	line[1] = 0;
	line[2] = (3ULL << 60) | (uint64_t)l2_len;
	memcpy((uint8_t *)(line + 3), pkt, l2_len);
	return dw_m1;
}
/* LMT-Hybrid (`256 B` wire / `252 B` L2 or any frame `> 108 B`):
 * Inline 42 B Eth/IPv4/UDP header inside hardware LMT line `lmt_id + line_idx`
 * (`NIX_SEND_IMM_S`, `apad = 6`, `size = 42`, padded to byte 80 / `line[10]`),
 * followed by 1-seg zero-copy `NIX_SEND_SG_S (segs = 1, df = 1, LDD)` pointing
 * to `pay_iova` (`pay_len` bytes). Total SQE = 96 B (`dw_m1 = 5`).
 */
static inline void
dpdk_sys_cn10k_lmt_write_hybrid_imm_sg1(const struct dpdk_sys_cn10k_txq_info *info,
					uint16_t lmt_id, uint16_t line_idx,
					const uint64_t hdr48[6],
					uint64_t pay_iova, uint16_t pay_len)
{
	uint64_t *line = (uint64_t *)((uintptr_t)info->lmt_base +
			  ((uint64_t)(lmt_id + line_idx) << 7));
	uint64_t total = 42ULL + (uint64_t)pay_len;
	line[0] = (info->send_hdr_w0 & 0xFFFFF00000000000ULL) | (5ULL << 40) | (1ULL << 19) | total;
	line[1] = 0;
	line[2] = (3ULL << 60) | (6ULL << 16) | 42ULL;
	line[3] = hdr48[0];
	line[4] = hdr48[1];
	line[5] = hdr48[2];
	line[6] = hdr48[3];
	line[7] = hdr48[4];
	line[8] = hdr48[5];
	line[9] = 0;
	line[10] = (4ULL << 60) | (1ULL << 48) | (uint64_t)pay_len;
	line[11] = pay_iova;
}

/* LMT-Hybrid for 62 B RoCEv2 UD header (`Eth14+IP20+UDP8+BTH12+DETH8`):
 *   - words 0..1  (0..15)   : NIX_SEND_HDR_S (`sizem1 = 6`, `df = 1`, `total = 62 + pay_len`)
 *   - word  2     (16..23)  : NIX_SEND_IMM_S (`subdc = 3`, `apad = 2`, `size = 62`)
 *   - words 3..10 (24..87)  : 2 B apad + 62 B RoCEv2 header (`hdr64[0..7]`)
 *   - word  11    (88..95)  : 8 B zero pad to 16 B subdescriptor boundary (byte 96)
 *   - words 12..13 (96..111): NIX_SEND_SG_S (`segs = 1, df = 1, LDD`) -> `pay_iova` (`pay_len` B)
 * Total SQE = 112 B (`dw_m1 = 6`, requires `NIX_MAXSQESZ_W16` via `MULTI_SEGS`).
 */
static inline void
dpdk_sys_cn10k_lmt_write_hybrid_imm62_sg1(const struct dpdk_sys_cn10k_txq_info *info,
					  uint16_t lmt_id, uint16_t line_idx,
					  const uint64_t hdr64[8],
					  uint64_t pay_iova, uint16_t pay_len)
{
	uint64_t *line = (uint64_t *)((uintptr_t)info->lmt_base +
			 ((uint64_t)(lmt_id + line_idx) << 7));
	uint64_t total = 62ULL + (uint64_t)pay_len;
	line[0] = (info->send_hdr_w0 & 0xFFFFF00000000000ULL) | (6ULL << 40) | (1ULL << 19) | total;
	line[1] = 0;
	line[2] = (3ULL << 60) | (2ULL << 16) | 62ULL;
	line[3] = hdr64[0];
	line[4] = hdr64[1];
	line[5] = hdr64[2];
	line[6] = hdr64[3];
	line[7] = hdr64[4];
	line[8] = hdr64[5];
	line[9] = hdr64[6];
	line[10] = hdr64[7];
	line[11] = 0;
	line[12] = (4ULL << 60) | (1ULL << 48) | (uint64_t)pay_len;
	line[13] = pay_iova;
}

/* Flush `1..=16` consecutive hardware LMT lines of uniform size `(dw_m1 + 1) * 16 B`
 * using a single `STEORL` WITHOUT `dsb st` (caller double-buffers banks `0..15` / `16..31`
 * and issues `dpdk_sys_cn10k_dsb_st()` immediately before firing the alternate bank).
 */
static inline void
dpdk_sys_cn10k_lmt_flush_bank16_nodsb(const struct dpdk_sys_cn10k_txq_info *info,
				      uint16_t lmt_id, uint16_t n_lines, uint8_t dw_m1)
{
	if (n_lines == 0)
		return;
	if (n_lines > 16)
		n_lines = 16;
	const uint64_t d = (uint64_t)(dw_m1 & 0x7u);
	const uint64_t pa = info->io_addr | (d << 4);
	const uint64_t all15 = (d * 0x0000049249249249ULL) << 19;
	uint64_t mask = (n_lines == 1) ? 0ULL :
			(((1ULL << (3u * (n_lines - 1u))) - 1ULL) << 19);
	uint64_t data = (uint64_t)lmt_id | ((uint64_t)(n_lines - 1u) << 12) | (all15 & mask);
	dpdk_sys_cn10k_lmt_steorl(data, pa);
}

/* Flush `1..=32` consecutive hardware LMT lines of uniform size `(dw_m1 + 1) * 16 B`
 * using 1 `STEORL` (`n <= 16`) or 2 back-to-back `STEORL`s (`17 <= n <= 32`) + `dsb st`.
 */
static inline void
dpdk_sys_cn10k_lmt_flush_uniform(const struct dpdk_sys_cn10k_txq_info *info,
				 uint16_t lmt_id, uint16_t n_lines, uint8_t dw_m1)
{
	if (n_lines == 0)
		return;
	if (n_lines > 32)
		n_lines = 32;
	const uint64_t d = (uint64_t)(dw_m1 & 0x7u);
	const uint64_t pa = info->io_addr | (d << 4);
	const uint64_t all15 = (d * 0x0000049249249249ULL) << 19;
	if (n_lines <= 16) {
		uint64_t mask = (n_lines == 1) ? 0ULL :
				(((1ULL << (3u * (n_lines - 1u))) - 1ULL) << 19);
		uint64_t data = (uint64_t)lmt_id | ((uint64_t)(n_lines - 1u) << 12) | (all15 & mask);
		dpdk_sys_cn10k_lmt_steorl(data, pa);
	} else {
		uint64_t data0 = (uint64_t)lmt_id | (15ULL << 12) | all15;
		dpdk_sys_cn10k_lmt_steorl(data0, pa);
		uint16_t rem = (uint16_t)(n_lines - 16u);
		uint64_t mask1 = (rem == 1) ? 0ULL :
				 (((1ULL << (3u * (rem - 1u))) - 1ULL) << 19);
		uint64_t data1 = (uint64_t)(lmt_id + 16u) | ((uint64_t)(rem - 1u) << 12) | (all15 & mask1);
		dpdk_sys_cn10k_lmt_steorl(data1, pa);
	}
	dpdk_sys_cn10k_dsb_st();
}

struct dpdk_sys_cn10k_sso_hws_prefix {
	uint64_t base;
	uint32_t gw_wdata;
	void *lookup_mem;
	uint64_t gw_rdata;
	uint8_t swtag_req;
	uint8_t hws_id;
};

static inline int
dpdk_sys_sso_init_ordered(uint8_t *dev_id_out, uint8_t nb_queues, uint8_t nb_ports,
			  uint32_t nb_events, uint32_t *max_q_out, uint32_t *max_p_out)
{
	uint8_t cnt = rte_event_dev_count();
	if (cnt == 0)
		return -19;
	uint8_t dev_id = 0;
	struct rte_event_dev_info info;
	memset(&info, 0, sizeof(info));
	int rc = rte_event_dev_info_get(dev_id, &info);
	if (rc < 0)
		return rc;
	if (max_q_out)
		*max_q_out = info.max_event_queues;
	if (max_p_out)
		*max_p_out = info.max_event_ports;
	if (nb_queues > info.max_event_queues || nb_ports > info.max_event_ports)
		return -22;

	struct rte_event_dev_config cfg;
	memset(&cfg, 0, sizeof(cfg));
	cfg.dequeue_timeout_ns = 0;
	cfg.nb_events_limit = (info.max_num_events < 0) ? -1 :
		((int32_t)nb_events > info.max_num_events ? info.max_num_events : (int32_t)nb_events);
	cfg.nb_event_queues = nb_queues;
	cfg.nb_event_ports = nb_ports;
	cfg.nb_event_queue_flows = info.max_event_queue_flows > 1024 ? 1024 : info.max_event_queue_flows;
	cfg.nb_event_port_dequeue_depth = 1;
	cfg.nb_event_port_enqueue_depth = 1;
	rc = rte_event_dev_configure(dev_id, &cfg);
	if (rc < 0)
		return rc;

	struct rte_event_queue_conf qconf;
	memset(&qconf, 0, sizeof(qconf));
	qconf.nb_atomic_flows = cfg.nb_event_queue_flows;
	qconf.nb_atomic_order_sequences = cfg.nb_event_queue_flows;
	qconf.event_queue_cfg = RTE_EVENT_QUEUE_CFG_ALL_TYPES;
	qconf.schedule_type = RTE_SCHED_TYPE_ORDERED;
	qconf.priority = RTE_EVENT_DEV_PRIORITY_NORMAL;
	for (uint8_t q = 0; q < nb_queues; q++) {
		rc = rte_event_queue_setup(dev_id, q, &qconf);
		if (rc < 0)
			return rc;
	}

	struct rte_event_port_conf pconf;
	memset(&pconf, 0, sizeof(pconf));
	pconf.new_event_threshold = cfg.nb_events_limit;
	pconf.dequeue_depth = 1;
	pconf.enqueue_depth = 1;
	for (uint8_t p = 0; p < nb_ports; p++) {
		rc = rte_event_port_setup(dev_id, p, &pconf);
		if (rc < 0)
			return rc;
		rc = rte_event_port_link(dev_id, p, NULL, NULL, 0);
		if (rc < 0)
			return rc;
	}

	rc = rte_event_dev_start(dev_id);
	if (rc < 0)
		return rc;
	if (dev_id_out)
		*dev_id_out = dev_id;
	return 0;
}

static inline uint64_t
dpdk_sys_sso_hws_base(uint8_t dev_id, uint8_t port_id)
{
	struct dpdk_sys_cn10k_sso_hws_prefix *ws =
		(struct dpdk_sys_cn10k_sso_hws_prefix *)rte_event_fp_ops[dev_id].data[port_id];
	return ws ? ws->base : 0;
}

static inline uint16_t
dpdk_sys_sso_enqueue_one(uint8_t dev_id, uint8_t port_id, uint8_t queue_id,
			 uint8_t op, uint8_t sched_type, uint32_t flow_id, uint64_t u64_val)
{
	struct rte_event ev;
	memset(&ev, 0, sizeof(ev));
	ev.flow_id = flow_id & 0xFFFFFu;
	ev.event_type = RTE_EVENT_TYPE_CPU;
	ev.op = op;
	ev.sched_type = sched_type;
	ev.queue_id = queue_id;
	ev.priority = RTE_EVENT_DEV_PRIORITY_NORMAL;
	ev.u64 = u64_val;
	return rte_event_enqueue_burst(dev_id, port_id, &ev, 1);
}

static inline uint16_t
dpdk_sys_sso_dequeue_one(uint8_t dev_id, uint8_t port_id, uint32_t *flow_id_out,
			 uint8_t *sched_type_out, uint64_t *u64_out)
{
	struct rte_event ev;
	uint16_t n = rte_event_dequeue_burst(dev_id, port_id, &ev, 1, 0);
	if (n) {
		if (flow_id_out)
			*flow_id_out = ev.flow_id;
		if (sched_type_out)
			*sched_type_out = ev.sched_type;
		if (u64_out)
			*u64_out = ev.u64;
	}
	return n;
}

static inline void
dpdk_sys_sso_swtag_norm(uint64_t ws_base, uint32_t tag, uint8_t tt)
{
	uint64_t val = (uint64_t)tag | ((uint64_t)(tt & 0x3u) << 32);
	*(volatile uint64_t *)(uintptr_t)(ws_base + 0xc10ull) = val;
}

static inline uint64_t
dpdk_sys_sso_swtag_wait(uint64_t ws_base)
{
	uintptr_t tag_op = (uintptr_t)(ws_base + 0x200ull);
	uint64_t tag;
	asm volatile(
		"	ldr %[tag], [%[tag_op]]\n"
		"	tbz %[tag], 62, 1f\n"
		"	sevl\n"
		"2:	wfe\n"
		"	ldr %[tag], [%[tag_op]]\n"
		"	tbnz %[tag], 62, 2b\n"
		"1:\n"
		: [tag] "=&r"(tag)
		: [tag_op] "r"(tag_op)
		: "memory");
	return tag;
}

static inline uint64_t
dpdk_sys_sso_head_wait(uint64_t ws_base)
{
	uintptr_t tag_op = (uintptr_t)(ws_base + 0x200ull);
	uint64_t tag;
	asm volatile(
		"	ldr %[tag], [%[tag_op]]\n"
		"	tbnz %[tag], 35, 1f\n"
		"	sevl\n"
		"2:	wfe\n"
		"	ldr %[tag], [%[tag_op]]\n"
		"	tbz %[tag], 35, 2b\n"
		"1:\n"
		: [tag] "=&r"(tag)
		: [tag_op] "r"(tag_op)
		: "memory");
	return tag;
}

static inline void
dpdk_sys_sso_swtag_flush(uint64_t ws_base)
{
	asm volatile("dmb ish" ::: "memory");
	*(volatile uint64_t *)(uintptr_t)(ws_base + 0x800ull) = 0;
}

static inline void
dpdk_sys_sso_swtag_untag(uint64_t ws_base)
{
	asm volatile("dmb ish" ::: "memory");
	*(volatile uint64_t *)(uintptr_t)(ws_base + 0x810ull) = 0;
}

static inline void
dpdk_sys_sso_stop_close(uint8_t dev_id)
{
	rte_event_dev_stop(dev_id);
	rte_event_dev_close(dev_id);
}
#else
static inline int dpdk_sys_cn10k_txq_inspect(uint16_t p, uint16_t q, struct dpdk_sys_cn10k_txq_info *o) { (void)p;(void)q;(void)o; return -1; }
static inline int64_t dpdk_sys_cn10k_tx_fc_avail(const struct dpdk_sys_cn10k_txq_info *i) { (void)i; return 0; }
static inline uint64_t dpdk_sys_cn10k_tx_fc_used_sqbs(const struct dpdk_sys_cn10k_txq_info *i) { (void)i; return 0; }
static inline void dpdk_sys_cn10k_lmt_steorl(uint64_t d, uint64_t p) { (void)d;(void)p; }
static inline struct dpdk_sys_lmt_prepared dpdk_sys_cn10k_prep_scalar_df1(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, const uint64_t *a, const uint16_t *b, uint16_t n) { struct dpdk_sys_lmt_prepared r={0,0,0}; (void)i;(void)l;(void)a;(void)b;(void)n; return r; }
static inline struct dpdk_sys_lmt_prepared dpdk_sys_cn10k_prep_vec4_df1(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, const uint64_t *a, const uint16_t *b, uint16_t n) { struct dpdk_sys_lmt_prepared r={0,0,0}; (void)i;(void)l;(void)a;(void)b;(void)n; return r; }
static inline struct dpdk_sys_lmt_prepared dpdk_sys_cn10k_prep_sg2_df1(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, const uint64_t *a, const uint16_t *b, const uint64_t *c, const uint16_t *d, uint16_t n) { struct dpdk_sys_lmt_prepared r={0,0,0}; (void)i;(void)l;(void)a;(void)b;(void)c;(void)d;(void)n; return r; }
static inline void dpdk_sys_cn10k_fire_prepared(const struct dpdk_sys_lmt_prepared *p) { (void)p; }
static inline void dpdk_sys_cn10k_dsb_st(void) {}
static inline void dpdk_sys_cn10k_lmt_write_imm60_apad6(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, uint16_t x, const uint64_t h[6], uint64_t s, uint64_t t, uint16_t f) { (void)i;(void)l;(void)x;(void)h;(void)s;(void)t;(void)f; }
static inline uint8_t dpdk_sys_cn10k_lmt_write_imm_raw(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, uint16_t x, const uint8_t *p, uint16_t len) { (void)i;(void)l;(void)x;(void)p;(void)len; return 0; }
static inline void dpdk_sys_cn10k_lmt_write_hybrid_imm_sg1(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, uint16_t x, const uint64_t h[6], uint64_t pi, uint16_t pl) { (void)i;(void)l;(void)x;(void)h;(void)pi;(void)pl; }
static inline void dpdk_sys_cn10k_lmt_flush_uniform(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, uint16_t n, uint8_t d) { (void)i;(void)l;(void)n;(void)d; }
static inline void dpdk_sys_cn10k_lmt_write_hybrid_imm62_sg1(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, uint16_t x, const uint64_t h[8], uint64_t pi, uint16_t pl) { (void)i;(void)l;(void)x;(void)h;(void)pi;(void)pl; }
static inline void dpdk_sys_cn10k_lmt_flush_bank16_nodsb(const struct dpdk_sys_cn10k_txq_info *i, uint16_t l, uint16_t n, uint8_t d) { (void)i;(void)l;(void)n;(void)d; }
static inline int dpdk_sys_sso_init_ordered(uint8_t *d, uint8_t q, uint8_t p, uint32_t e, uint32_t *mq, uint32_t *mp) { (void)d;(void)q;(void)p;(void)e;(void)mq;(void)mp; return -1; }
static inline uint64_t dpdk_sys_sso_hws_base(uint8_t d, uint8_t p) { (void)d;(void)p; return 0; }
static inline uint16_t dpdk_sys_sso_enqueue_one(uint8_t d, uint8_t p, uint8_t q, uint8_t o, uint8_t s, uint32_t f, uint64_t u) { (void)d;(void)p;(void)q;(void)o;(void)s;(void)f;(void)u; return 0; }
static inline uint16_t dpdk_sys_sso_dequeue_one(uint8_t d, uint8_t p, uint32_t *f, uint8_t *s, uint64_t *u) { (void)d;(void)p;(void)f;(void)s;(void)u; return 0; }
static inline void dpdk_sys_sso_swtag_norm(uint64_t b, uint32_t t, uint8_t tt) { (void)b;(void)t;(void)tt; }
static inline uint64_t dpdk_sys_sso_swtag_wait(uint64_t b) { (void)b; return 0; }
static inline uint64_t dpdk_sys_sso_head_wait(uint64_t b) { (void)b; return 0; }
static inline void dpdk_sys_sso_swtag_flush(uint64_t b) { (void)b; }
static inline void dpdk_sys_sso_swtag_untag(uint64_t b) { (void)b; }
static inline void dpdk_sys_sso_stop_close(uint8_t d) { (void)d; }
#endif
