//! MRV-297 Shared Wire Helpers & Atomic Lock Table for Receiver-Side Batching Workloads:
//! 1. `echo`    (MRV-313): 64 B Maglev/Echo unified offered-load sweep (Adaptive vs K=1 vs Hold-K=64 vs SDP)
//! 2. `bimodal` (MRV-314): Shinjuku/Shenango bimodal service time (95% short + 5% long)
//! 3. `lock`    (MRV-315): Zipf-contended multi-hop chained distributed lock / OCC transactions (`LOCK -> READ -> UNLOCK`)

use std::sync::atomic::{AtomicU32, Ordering};

pub const RAW_SEQ_MASK: u64 = mrv282::RAW_SEQ_MASK; // 48 bits [0..48)

/// Extract `(rpc_seq, flags, op)` from 64-bit `meta` at `pkt[42..50]`.
#[inline(always)]
pub const fn unpack_meta_flags(meta: u64) -> (u64, u8, u8) {
    (
        meta & RAW_SEQ_MASK,
        ((meta >> 48) & 0xff) as u8,
        ((meta >> 56) & 0xff) as u8,
    )
}

/// Pack `(rpc_seq, flags, op)` into 64-bit `meta` at `pkt[42..50]`.
#[inline(always)]
pub const fn pack_meta_flags(rpc_seq: u64, flags: u8, op: u8) -> u64 {
    (rpc_seq & RAW_SEQ_MASK) | ((flags as u64) << 48) | ((op as u64) << 56)
}

/// Bimodal request classes carried in `flags` (`meta[48..56)`).
pub const CLASS_SHORT: u8 = 0;
pub const CLASS_LONG: u8 = 1;

/// Distributed lock ops carried in `flags` (`meta[48..56)`) on request.
pub const LOCK_OP_ACQUIRE: u8 = 1;
pub const LOCK_OP_READ: u8 = 2;
pub const LOCK_OP_RELEASE: u8 = 3;

/// Distributed lock status returned in `flags` (`meta[48..56)`) on reply.
pub const LOCK_STATUS_OK: u8 = 0;
pub const LOCK_STATUS_ABORT: u8 = 1;

/// Cache-line padded atomic lock slot (or compact 4 B slot; 64 B padding avoids false sharing across cores).
#[repr(C, align(64))]
pub struct LockSlot {
    pub owner: AtomicU32,
}

pub struct LockTable {
    slots: Vec<LockSlot>,
    mask: usize,
}

impl LockTable {
    pub fn new(num_locks: usize) -> Self {
        let cap = num_locks.next_power_of_two().max(64);
        let mut slots = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots.push(LockSlot {
                owner: AtomicU32::new(0),
            });
        }
        Self {
            slots,
            mask: cap - 1,
        }
    }

    pub fn reset(&self) {
        for s in &self.slots {
            s.owner.store(0, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub fn try_acquire(&self, lock_id: u32, tx_id: u32) -> u8 {
        let owner = tx_id | 1; // guaranteed non-zero
        let slot = unsafe { self.slots.get_unchecked((lock_id as usize) & self.mask) };
        match slot
            .owner
            .compare_exchange(0, owner, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => LOCK_STATUS_OK,
            Err(_) => LOCK_STATUS_ABORT,
        }
    }

    #[inline(always)]
    pub fn read_verify(&self, lock_id: u32, tx_id: u32) -> u8 {
        let owner = tx_id | 1;
        let slot = unsafe { self.slots.get_unchecked((lock_id as usize) & self.mask) };
        if slot.owner.load(Ordering::Acquire) == owner {
            LOCK_STATUS_OK
        } else {
            LOCK_STATUS_ABORT
        }
    }

    #[inline(always)]
    pub fn release(&self, lock_id: u32, tx_id: u32) -> u8 {
        let owner = tx_id | 1;
        let slot = unsafe { self.slots.get_unchecked((lock_id as usize) & self.mask) };
        let _ = slot
            .owner
            .compare_exchange(owner, 0, Ordering::AcqRel, Ordering::Relaxed);
        LOCK_STATUS_OK
    }
}
