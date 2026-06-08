//! FRAM-backed persistence for the persistent-memory (`.pmem`) section.
//!
//! IntOS keeps all persistent state -- the PM heaps, task control blocks and
//! the undo journals -- in the `.pmem` section, which on this board lives in
//! *volatile* SRAM. To survive a real power loss we snapshot the whole section
//! to the external CY15B108QI F-RAM at transaction-commit boundaries and
//! restore it on the next cold boot.
//!
//! Because IntOS uses undo logging, any instantaneous `(data + journals)` image
//! is recoverable: after restoring it, the normal `journal.recover()` path rolls
//! back whatever transaction was in flight when the snapshot was taken. So a
//! whole-section snapshot taken at any point is consistent -- provided the
//! snapshot itself is atomic against (a) a context switch mid-copy and (b) a
//! power loss mid-write.
//!
//!   (a) is handled by taking the snapshot inside `with_no_interrupt`.
//!   (b) is handled by double-buffering: two slots in F-RAM, each tagged with a
//!       monotonic sequence number and a validity magic written *last*. A power
//!       loss during a write leaves that slot's magic absent/partial, so the
//!       previous slot (lower seq, fully valid) is used on the next boot.

use core::arch::asm;
use super::spi_fram;

extern "C" {
    static mut _spmem: u8;
    static mut _epmem: u8;
}

/// Two snapshot slots, placed well clear of the addresses the boot self-test
/// pokes (0x000000 and 0x0FFFF0). 128 KB stride leaves ample room for `.pmem`
/// to grow (currently ~21 KB) while still using only a fraction of the 1 MB part.
const SLOT_A_BASE: u32 = 0x01_0000;
const SLOT_B_BASE: u32 = 0x03_0000;

/// Per-slot layout: [ seq:u32 | sig:u32 | len:u32 | data:len | magic:u32 ].
const OFF_SEQ: u32 = 0;
const OFF_SIG: u32 = 4;
const OFF_LEN: u32 = 8;
const OFF_DATA: u32 = 12;
const VALID_MAGIC: u32 = 0x494E_5453; // "INTS"

/// Firmware signature: a value that changes whenever the code is recompiled,
/// derived from the runtime addresses of two address-taken functions (function
/// layout shifts on any recompile -- different benchmark, feature flag, etc).
///
/// A `.pmem` snapshot embeds absolute code addresses (task entry points in
/// `task_func`, and saved PCs on each task stack). Restoring a snapshot written
/// by a *different* binary would resume tasks at stale addresses -> HARD FAULT.
/// `restore` stamps every snapshot with this signature and rejects any snapshot
/// whose signature differs, so a firmware change cleanly falls back to a cold
/// start instead of faulting.
fn firmware_sig() -> u32 {
    let a = restore as usize as u32;
    let b = crate::task::idle_fn as usize as u32;
    a.rotate_left(13) ^ b.wrapping_mul(0x9E37_79B1)
}

/// Sequence number of the snapshot currently in F-RAM, and the slot to write
/// next. Volatile (reset on every boot) and re-derived from F-RAM in `restore`.
static mut LAST_SEQ: u32 = 0;
static mut NEXT_SLOT_IS_B: bool = false;

/// Persistent boot counter -- lets the power-cycle demo show that PM survived.
#[link_section = ".pmem"]
static mut BOOT_COUNT: u32 = 0;

/// Mask all maskable interrupts via BASEPRI, returning the previous value.
/// We use the raw register (not `critical::with_no_interrupt`) because that
/// path bumps a counter that itself lives in `.pmem` -- which would be captured
/// mid-increment by the very snapshot we are about to take.
#[inline(always)]
unsafe fn mask_interrupts() -> u32 {
    let saved: u32;
    asm!("mrs {}, basepri", out(reg) saved);
    asm!("msr basepri, {}", in(reg) 0xffu32, options(nomem, nostack));
    asm!("isb", "dsb");
    saved
}
#[inline(always)]
unsafe fn restore_interrupts(saved: u32) {
    asm!("msr basepri, {}", in(reg) saved, options(nomem, nostack));
}

fn pmem_start() -> *mut u8 {
    unsafe { &mut _spmem as *mut u8 }
}
fn pmem_len() -> usize {
    unsafe { &_epmem as *const u8 as usize - &_spmem as *const u8 as usize }
}

fn read_u32(addr: u32) -> u32 {
    let mut b = [0u8; 4];
    spi_fram::read(addr, &mut b);
    u32::from_le_bytes(b)
}
fn write_u32(addr: u32, v: u32) {
    spi_fram::write(addr, &v.to_le_bytes());
}

/// Return the slot's sequence number if it holds a valid snapshot for the
/// current `.pmem` length, else `None`.
fn slot_seq_if_valid(base: u32, expected_len: usize, sig: u32) -> Option<u32> {
    if read_u32(base + OFF_SIG) != sig {
        return None;
    }
    let len = read_u32(base + OFF_LEN) as usize;
    if len != expected_len {
        return None;
    }
    let magic = read_u32(base + OFF_DATA + len as u32);
    if magic != VALID_MAGIC {
        return None;
    }
    Some(read_u32(base + OFF_SEQ))
}

/// One-time maintenance: invalidate both F-RAM snapshot slots so the next boot
/// is a cold start (`BOOT_COUNT` restarts at 1).
///
/// Built only with the `fram_wipe` cargo feature. Because it zeroes each slot's
/// `len` header, and a zero length can never match the real `.pmem` length,
/// `slot_seq_if_valid` rejects both slots and `restore()` returns `false`.
/// Runs in board `init()`, i.e. *before* `restore()` in `init_ram`, so the wipe
/// takes effect on the very same boot. Flash once with this feature, observe
/// `Boot #1 (cold start)`, then reflash without it to continue from the fresh
/// baseline.
#[cfg(feature = "fram_wipe")]
pub fn wipe_slots() {
    write_u32(SLOT_A_BASE + OFF_SEQ, 0);
    write_u32(SLOT_A_BASE + OFF_LEN, 0);
    write_u32(SLOT_B_BASE + OFF_SEQ, 0);
    write_u32(SLOT_B_BASE + OFF_LEN, 0);
    super::console_line(format_args!(
        "[PM] FRAM snapshot slots wiped -- next boot is a cold start"
    ));
}

/// Restore `.pmem` from the freshest valid F-RAM snapshot.
///
/// Returns `true` if a snapshot was restored (warm boot), `false` if no valid
/// snapshot exists (first-ever boot) -- in which case the caller should fall
/// back to the flash image.
pub fn restore() -> bool {
    let len = pmem_len();
    let sig = firmware_sig();
    let a = slot_seq_if_valid(SLOT_A_BASE, len, sig);
    let b = slot_seq_if_valid(SLOT_B_BASE, len, sig);

    let (base, seq, picked_b) = match (a, b) {
        (None, None) => return false,
        (Some(sa), None) => (SLOT_A_BASE, sa, false),
        (None, Some(sb)) => (SLOT_B_BASE, sb, true),
        (Some(sa), Some(sb)) => {
            if sa >= sb {
                (SLOT_A_BASE, sa, false)
            } else {
                (SLOT_B_BASE, sb, true)
            }
        }
    };

    unsafe {
        let dst = core::slice::from_raw_parts_mut(pmem_start(), len);
        spi_fram::read(base + OFF_DATA, dst);
        LAST_SEQ = seq;
        // Write the *other* slot next so we never overwrite the one we restored.
        NEXT_SLOT_IS_B = !picked_b;
    }
    true
}

/// Snapshot the whole `.pmem` section into the next F-RAM slot.
///
/// Called at transaction-commit boundaries. Interrupts are disabled for the
/// duration so the RAM image cannot change underneath us; the validity magic is
/// written last so a power loss mid-snapshot cannot corrupt the previous slot.
pub fn checkpoint() {
    let len = pmem_len();
    unsafe {
        let saved = mask_interrupts();

        let base = if NEXT_SLOT_IS_B { SLOT_B_BASE } else { SLOT_A_BASE };
        let seq = LAST_SEQ.wrapping_add(1);

        // Invalidate this slot first (in case an old, longer image lived here).
        write_u32(base + OFF_DATA + len as u32, 0);
        // Header, then the live PM image, then the validity magic LAST.
        write_u32(base + OFF_SEQ, seq);
        write_u32(base + OFF_SIG, firmware_sig());
        write_u32(base + OFF_LEN, len as u32);
        let src = core::slice::from_raw_parts(pmem_start(), len);
        spi_fram::write(base + OFF_DATA, src);
        write_u32(base + OFF_DATA + len as u32, VALID_MAGIC);

        LAST_SEQ = seq;
        NEXT_SLOT_IS_B = !NEXT_SLOT_IS_B;

        restore_interrupts(saved);
    }
}

/// Bump and report the persistent boot counter, then snapshot so the increment
/// itself is durable. Called from `init_ram` once `.pmem` is valid.
pub fn on_boot(restored: bool) {
    unsafe {
        BOOT_COUNT = BOOT_COUNT.wrapping_add(1);
        super::console_line(format_args!(
            "[PM] Boot #{} ({})",
            BOOT_COUNT,
            if restored {
                "resumed from FRAM"
            } else {
                "cold start"
            }
        ));
        checkpoint();
    }
}
