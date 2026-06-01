# Porting IntOS to the STM32F4-Discovery (STM32F407G) with External F-RAM

This document explains, in full detail, every change made to bring IntOS up on
the **STM32F4-Discovery** board (MCU: **STM32F407VG**), including a serial/debug
console and **crash-consistent persistent memory backed by an external SPI
F-RAM** (Infineon/Cypress **CY15B108QI**, 8 Mbit).

It is written to be read top-to-bottom by someone who has just cloned the repo
and wants to understand *what was added, why, and how it all fits together*.

> Branch: `stm32f407g-support`
> Commits: `2f5a20f` (board bring-up) and `ff694b4` (F-RAM persistence)

---

## Table of contents

1. [Background you need first](#1-background-you-need-first)
2. [The big picture: what we added and why](#2-the-big-picture)
3. [Hardware: board + F-RAM wiring](#3-hardware)
4. [Build-system changes](#4-build-system-changes)
5. [The linker script](#5-the-linker-script)
6. [The board module](#6-the-board-module)
7. [The serial/console backends (UART + semihosting)](#7-console-backends)
8. [The SPI F-RAM driver](#8-the-spi-f-ram-driver)
9. [Persistent memory: the F-RAM snapshot layer](#9-persistent-memory)
10. [The boot flow, end to end](#10-the-boot-flow)
11. [Benchmark / misc per-board constants](#11-per-board-constants)
12. [How to build, flash, and debug](#12-how-to-build-flash-and-debug)
13. [How to test power-failure persistence](#13-testing-persistence)
14. [Known limitations & next steps](#14-limitations)
15. [File-by-file change summary](#15-file-by-file-summary)

---

## 1. Background you need first

**What is IntOS?**
IntOS is an *intermittent* RTOS: it is designed for devices that lose power
frequently and must resume correctly afterward. It does this with **persistent
memory (PM)** and **transactions**: program state that must survive power loss
lives in a special memory section, and changes to it are wrapped in transactions
that are **crash-consistent** (either fully applied or fully rolled back).

**How PM works (undo logging).**
- Variables that must persist are placed in a linker section called **`.pmem`**.
- Before code modifies a PM variable inside a transaction, the *old* value is
  copied into a **journal** (also in `.pmem`). Then the new value is written
  **in place**.
- On **commit**, the journal is cleared (`tail = 0`).
- On **crash**, recovery walks the journal **backwards** and copies the saved
  old values back — undoing any half-finished transaction. This is the
  `Journal::recover()` function in `src/pmem.rs`.

The crucial consequence: **the entire `.pmem` section (data + journals) is the
persistent state.** If you have a consistent copy of `.pmem`, the normal recovery
logic can always bring the system back to a consistent point.

**Why the STM32F407 is special here.**
The two "real hardware" boards IntOS already supported put `.pmem` in genuine
non-volatile memory:
- MSP430FR5994 → on-chip **FRAM** (memory-mapped, byte-addressable)
- Apollo4 Blue Plus → on-chip **MRAM**

The STM32F407 has **no on-chip non-volatile RAM**. Its `.pmem` section lives in
ordinary **SRAM**, which is wiped on every power loss. So to make IntOS actually
intermittent on this board, we add an **external F-RAM chip over SPI** and copy
`.pmem` to/from it. That is the heart of this port.

**Architecture facts (so the toolchain choices make sense).**
- STM32F407 core = ARM **Cortex-M4F** (ARMv7E-M, has an FPU).
- Rust target triple = **`thumbv7em-none-eabihf`** (the `hf` = hardware float).
- This is the *same* target and the *same* `armv7em` cfg already used by the
  `apollo4bp` board, so no new toolchain was needed.
- Toolchain pin: `nightly-2022-04-01` (set by the repo's `rust-toolchain`).

---

## 2. The big picture

We added a new board called **`stm32f407g`**. Conceptually the port has two
layers:

```
   ┌──────────────────────────────────────────────────────────────┐
   │ IntOS kernel (unchanged core: scheduler, PM, transactions)    │
   └──────────────────────────────────────────────────────────────┘
        │ board_init()        │ hprintln()        │ commit()
        ▼                     ▼                    ▼
   ┌─────────────┐      ┌──────────────┐    ┌───────────────────────┐
   │ stm32f407g  │      │  console     │    │ pm_persist::checkpoint │
   │   ::init()  │      │ (semihosting)│    │  (snapshot .pmem →     │
   └─────────────┘      └──────────────┘    │   external F-RAM)      │
        │                                    └───────────────────────┘
        ▼                                              │ SPI1
   ┌─────────────┐                             ┌───────────────┐
   │ spi_fram::  │◄────────────────────────────│  CY15B108QI   │
   │   init()    │   read()/write() bursts     │   8 Mbit FRAM │
   └─────────────┘                             └───────────────┘
```

- **Layer 1 — board bring-up (commit `2f5a20f`).** Make the board build, boot,
  print debug output, and run a benchmark. PM still lives in volatile SRAM here.
- **Layer 2 — persistence (commit `ff694b4`).** Add the SPI F-RAM driver and the
  snapshot/restore logic so `.pmem` survives real power loss.

---

## 3. Hardware

### 3.1 Board

STM32F4-Discovery. Programmed/debugged through the **on-board ST-LINK/V2.1**
(the **mini-USB connector CN1** at the top edge of the board). No external
programmer needed.

### 3.2 External F-RAM: CY15B108QI

- 8 Mbit = **1 MByte**, SPI, 20 MHz max, 3.3 V, **24-bit addressing**.
- Standard SPI FRAM command set: `WREN 0x06`, `WRITE 0x02`, `READ 0x03`,
  `RDSR 0x05`, `RDID 0x9F`.
- Byte-addressable, **no erase, no page boundaries**, ~50 ns access — and
  supports **burst** transfers (one opcode + 24-bit address, then stream as many
  bytes as you like with auto-incrementing address).

### 3.3 Wiring (SPI1)

| FRAM pin | FRAM signal | STM32 pin | STM32 function   |
|---------:|:------------|:---------:|:-----------------|
| 1        | CS#         | **PB0**   | GPIO out (software CS) |
| 2        | SO  (MISO)  | **PA6**   | SPI1_MISO (AF5)  |
| 3        | WP#         | **3V3**   | tie high (disable write protect) |
| 4        | VSS         | **GND**   | ground |
| 5        | SI  (MOSI)  | **PA7**   | SPI1_MOSI (AF5)  |
| 6        | SCK         | **PA5**   | SPI1_SCK  (AF5)  |
| 7        | HOLD#       | **3V3**   | tie high (disable hold) |
| 8        | VDD         | **3V3**   | 3.3 V power |

Notes:
- Pins 3, 7, 8 are all the **same 3.3 V net** — only **one** `3V` wire from the
  board is needed; bridge WP#/HOLD# to VDD on the breadboard.
- Add a **100 nF** decoupling cap across VDD/VSS, and a **10 kΩ pull-up on CS#
  (PB0) to 3V3** so the FRAM stays deselected before firmware drives the pin.
- The on-board accelerometer also sits on SPI1 (PA5/6/7) with its CS on **PE3**;
  leave PE3 alone — its reset pull-up keeps it deselected.
- For the serial-UART alternative (optional), USART2 TX is on **PA2**.

---

## 4. Build-system changes

### 4.1 `compile.py`

`compile.py` is the project's build wrapper — it assembles environment variables
and a `cargo build` command. We added `stm32f407g` as a `--board` choice:

```python
parser.add_argument(
    "--board",
    choices=["apollo4bp", "msp430fr5994", "qemu", "stm32f407g"],   # ← added
    default="msp430fr5994",
    ...
)
```

No other change is needed in `compile.py`: the existing logic already routes any
non-MSP430 board to the `thumbv7em-none-eabihf` target.

```python
if args.board == "msp430fr5994":
    target = "msp430-none-elf"
else:
    target = "thumbv7em-none-eabihf"   # ← stm32f407g lands here
```

### 4.2 `build.rs`

`build.rs` runs before compilation and emits two things based on the board:
1. which **linker script** to use, and
2. compile-time **`cfg` flags** (`board="..."`, and `armv7em`).

We added a match arm:

```rust
"stm32f407g" => {
    ld_script_path.push_str("stm32f407g");        // → link_scripts/link_stm32f407g.x
    board_flag = "stm32f407g";                    // → cfg(board = "stm32f407g")
    println!("cargo:rustc-cfg=armv7em");          // → cfg(armv7em)  (Cortex-M4)
}
```

`board_flag` becomes the `--cfg board="stm32f407g"` used everywhere in the source
to conditionally compile board-specific code. `armv7em` selects the Cortex-M4
code paths (e.g. the DWT cycle counter, FPU config).

---

## 5. The linker script

**File: `link_scripts/link_stm32f407g.x`** (new). Modeled on `link_qemu.x`.

The job of this script is to lay out the STM32F407's memory map and define the
symbols the startup code uses.

```
MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 1024K
  RAM   : ORIGIN = 0x20000000, LENGTH = 128K
}
```

- **FLASH** — 1 MB internal flash at `0x08000000`. Code + read-only data live
  here, plus the *initial* images of `.data` and `.pmem`.
- **RAM** — 128 KB SRAM at `0x20000000` (this is SRAM1 112K + SRAM2 16K, which
  are contiguous). The 64 KB CCM RAM at `0x10000000` is **not** used (DMA can't
  reach it and it's not contiguous).

Key sections:

| Section | Where it runs | Loaded from | Meaning |
|---|---|---|---|
| `.vector_table` | FLASH start | FLASH | Cortex-M interrupt vectors; first word = initial stack pointer |
| `.text` | FLASH | FLASH | code |
| `.rodata` | FLASH | FLASH | constants |
| `.bss` | RAM | (zeroed) | zero-initialized statics |
| `.data` | RAM | FLASH (`AT>FLASH`) | initialized statics; copied to RAM at boot |
| **`.pmem`** | RAM | FLASH (`AT>FLASH`) | **persistent memory** (heaps, tasks, journals) |

The script defines `_spmem` / `_epmem` (start/end of `.pmem` in RAM) and
`_sipmem` (the load address in flash, i.e. the *initial* PM image). The startup
code uses these to initialize PM — and on this board, the persistence layer uses
`_spmem`/`_epmem` to know exactly which bytes to snapshot to F-RAM.

> Important: on this board `.pmem` is in **volatile** RAM. The flash copy at
> `_sipmem` is only the *factory default* image used on a cold boot.

---

## 6. The board module

**Directory: `src/board/stm32f407g/`** (new), containing four files:

| File | Purpose |
|---|---|
| `mod.rs` | board entry point, console routing, memory-budget constants |
| `uart.rs` | USART2 serial console (optional, kept for reference) |
| `spi_fram.rs` | SPI1 driver for the CY15B108QI F-RAM |
| `pm_persist.rs` | snapshot/restore of `.pmem` to/from F-RAM |

### 6.1 `mod.rs`

Three responsibilities:

**(a) Board init** — called very early in boot (`board_init()` in
`src/board/mod.rs`):

```rust
pub fn init() {
    spi_fram::init();                                   // bring up SPI1 + FRAM
    console_line(format_args!("\n=== STM32F407 IntOS boot ==="));
    fram_self_test();                                   // verify FRAM wiring
}
```

**(b) Console routing** — `stm32_hprintln` / `stm32_hprint` are what the kernel's
`board::hprintln`/`hprint` call. They funnel into `console_line`/`console`, which
use **ARM semihosting** (see §7).

**(c) Memory-budget constants** — these size the heaps, journals, stacks, and
task table. We deliberately mirror the **QEMU** values because the STM32F407 has
128 KB RAM (comparable budget), and QEMU's numbers are proven across all
benchmarks:

```rust
pub(super) const HEAP_SIZE: usize = 8;              // volatile bump heap
pub(super) const PM_HEAP_SIZE_PER_TASK: usize = 800;
pub(super) const BOOT_PM_HEAP_SIZE: usize = 1024;
pub(super) const PM_JOURNAL_SIZE: usize = 1024;    // undo-log size per journal
pub(super) const STACK_SIZE: usize = 1024;
pub(super) const TASK_NUM_LIMIT: usize = 6;
pub const PM_HEAP_SIZE: usize = PM_HEAP_SIZE_PER_TASK * (TASK_NUM_LIMIT - 1);
```

There's also `CLK_RELOAD_VALUE` (SysTick reload) and, under the `power_failure`
feature, the failure-injection timing constants.

### 6.2 Wiring into `src/board/mod.rs`

`src/board/mod.rs` is the board-agnostic dispatcher. We added a
`#[cfg(board="stm32f407g")]` arm in **six** places so the kernel resolves to our
implementation:

1. `pub mod stm32f407g;`
2. `board_init()` → `stm32f407g::init()`
3. `hprintln()` → `stm32f407g::stm32_hprintln(args)`
4. `hprint()` → `stm32f407g::stm32_hprint(args)`
5. the `board!` macro → `crate::board::stm32f407g::$var`
6. the const re-export block (`HEAP_SIZE`, `PM_HEAP_SIZE_PER_TASK`, …)

---

## 7. Console backends

The board has **two** ways to produce debug output. We ended up defaulting to
the second.

### 7.1 USART2 over a USB-UART adapter (`uart.rs`)

A minimal blocking USART2 TX driver:
- USART2 is on **APB1**; pin **PA2** = TX (alternate function **AF7**).
- 115200 baud, 8 data bits, no parity, 1 stop bit (8N1).
- Baud rate register `BRR` is hardcoded for **PCLK1 = 16 MHz** (the HSI default,
  no PLL): `BRR = (8 << 4) | 11 = 0x8B`.
- `UartWriter` implements `core::fmt::Write`, translating `\n` → `\r\n`.

This works, but requires an external USB-UART adapter wired to PA2/GND. In
practice cheap PL2303 adapters proved flaky, so we switched the default to
semihosting. The UART module is **kept** in the tree; to use it, route
`stm32_hprint`/`stm32_hprintln` back to `uart::hprint`/`uart::hprintln` and call
`uart::init()` in `init()`.

### 7.2 ARM semihosting over ST-LINK (default)

Semihosting is a mechanism where the target executes a special `BKPT 0xAB`
instruction and the **attached debugger** (OpenOCD via ST-LINK) services the I/O.
Output appears directly in the OpenOCD terminal — **no extra cable**.

```rust
fn console_line(args: core::fmt::Arguments) {
    #[cfg(target_arch = "arm")]
    { let _ = cortex_m_semihosting::hprintln!("{}", args); }
}
```

The `cortex-m-semihosting` crate was already a dependency (the QEMU board uses
it). This is the same model the README describes for the Apollo4 board.

**Trade-off to understand:** semihosting **halts the core** at every print until
the debugger services it. So the firmware **only runs while OpenOCD is attached
with semihosting enabled**, and printing is slow (each character round-trips
through SWD). That's fine for functional evaluation.

---

## 8. The SPI F-RAM driver

**File: `src/board/stm32f407g/spi_fram.rs`** (new).

A minimal, blocking SPI1 master driver plus the FRAM command helpers. Register
access uses the `volatile-register` crate (`RW<u32>`), with raw peripheral base
addresses:

```
RCC   = 0x4002_3800
GPIOA = 0x4002_0000
GPIOB = 0x4002_0400
SPI1  = 0x4001_3000
```

### 8.1 `init()`

1. Enable clocks: GPIOA + GPIOB (`RCC_AHB1ENR`), SPI1 (`RCC_APB2ENR`).
2. Configure **PA5/PA6/PA7** as alternate-function **AF5** (SPI1), high speed.
3. Configure **PB0** as a push-pull output (software chip-select), idle **high**.
4. Configure SPI1: **master, mode 0** (CPOL=0/CPHA=0), 8-bit frames, software
   NSS held high (`SSM|SSI`), baud = **PCLK2/4**. At HSI default PCLK2 = 16 MHz,
   so SPI clock ≈ **4 MHz** (deliberately conservative for breadboard wiring;
   the FRAM itself is rated to 20 MHz).

### 8.2 Transfers

```rust
fn xfer(b: u8) -> u8 { /* write DR, wait TXE then RXNE, read DR */ }
fn cs_low()/cs_high() { /* drive PB0 via BSRR */ }
```

SPI is full-duplex: every byte you send clocks a byte back. `xfer` does one
byte each way. **8-bit access to the data register is required** when the frame
size is 8 bits (writing a 32-bit word would send two frames).

### 8.3 FRAM operations (burst mode)

```rust
pub fn read(addr: u32, buf: &mut [u8]);   // 0x03 + 24-bit addr, then read N
pub fn write(addr: u32, buf: &[u8]);      // 0x06 (WREN); 0x02 + addr, write N
pub fn rdid(buf: &mut [u8]);              // 0x9F, read up to 9 ID bytes
```

`read`/`write` use the FRAM's **burst** capability: send the opcode + 24-bit
address once, then stream the whole buffer while the chip auto-increments the
address. So a full `.pmem` snapshot is a *single* SPI transaction, not thousands.

> `write()` issues `WREN` (write-enable) before each write, as the FRAM requires.

### 8.4 The boot self-test (`fram_self_test` in `mod.rs`)

On every boot we:
1. Read the JEDEC ID (`RDID`). A correctly wired CY15B108QI returns continuation
   bytes `7f …` and the Cypress manufacturer code **`c2`** — e.g.
   `01 2f c2 7f 7f 7f 7f 7f 7f`. An all-`00` or all-`ff` response means a wiring
   or power fault, and we print a hint and bail.
2. Do a **non-destructive** read/write/readback of a 16-byte pattern at both
   `0x000000` and `0x0FFFF0`. Using both ends of the 1 MB address space catches a
   stuck address line. The original bytes are restored afterward, so this does
   **not** disturb the persistence slots (which live at `0x10000`/`0x30000`).

This is why, when wiring is good, you see:

```
FRAM RDID: 01 2f c2 7f 7f 7f 7f 7f 7f
FRAM @ 0x000000: OK
FRAM @ 0x0ffff0: OK
FRAM self-test: PASS
```

---

## 9. Persistent memory

**File: `src/board/stm32f407g/pm_persist.rs`** (new). This is the conceptual
heart of the port.

### 9.1 The core idea

`.pmem` lives in volatile SRAM. To make it durable, we keep a **copy in F-RAM**
and:
- **restore** it on boot (so the system resumes where it left off), and
- **checkpoint** (snapshot) it to F-RAM at transaction-commit boundaries (so the
  durable copy stays up to date).

Because IntOS uses undo logging, **any** `(data + journals)` image of `.pmem` is
recoverable: after restoring it, the normal `journal.recover()` path rolls back
whatever transaction was in flight at snapshot time. So snapshotting the **whole
section** at a commit boundary is always consistent.

### 9.2 Why not "write-through every store"?

We discussed two strategies:
- **Write-through:** mirror every individual PM write to F-RAM. This matches NVM
  semantics exactly, but IntOS hands out raw `&mut T` references into PM (via
  `PMVar::borrow_mut`, `PMPtr::as_mut`, …) — there is **no single choke point**
  per store to intercept. So true write-through would require rewriting the PM
  access model.
- **Snapshot-on-commit (chosen):** copy the whole `.pmem` blob at commit
  boundaries. Keeps PM byte-addressable and fast in RAM; pays SPI cost only at
  commits. This is what we implemented.

### 9.3 Two atomicity hazards, and how they're handled

A snapshot must be atomic against two things:

**(a) A context switch mid-copy.** Reading 21 KB over SPI takes tens of ms; if a
SysTick interrupt switched tasks mid-copy and another task modified `.pmem`,
the snapshot would be torn. **Fix:** mask interrupts during the snapshot.

But we can't use `critical::with_no_interrupt`, because *its nesting counter is
itself a PM variable* (`NESTING_CNT` in `.pmem`) — it would be captured
mid-increment by the very snapshot we're taking. Instead we mask interrupts with
**raw `BASEPRI` save/restore**, which touches no memory:

```rust
unsafe fn mask_interrupts() -> u32 {
    let saved: u32;
    asm!("mrs {}, basepri", out(reg) saved);
    asm!("msr basepri, {}", in(reg) 0xffu32, options(nomem, nostack));
    asm!("isb", "dsb");
    saved                                   // caller restores this afterward
}
```

**(b) A power loss mid-write.** If power drops while we're writing the snapshot,
that copy is half-old/half-new = garbage. **Fix:** **double-buffering**. We keep
**two** slots in F-RAM and alternate between them. A snapshot is only "valid" if
its magic word is present, and we write that magic **last**. So a power loss
during a write leaves the in-progress slot invalid, and the *previous* slot
(fully valid, one sequence number older) is used on the next boot.

### 9.4 The F-RAM layout

Two slots, placed clear of the self-test addresses:

```
SLOT_A_BASE = 0x01_0000
SLOT_B_BASE = 0x03_0000          (128 KB apart; .pmem is only ~21 KB)

per slot:  [ seq:u32 | len:u32 | data: len bytes | magic:u32 ]
            OFF_SEQ=0  OFF_LEN=4  OFF_DATA=8        (written LAST)
magic = 0x494E_5453  ("INTS")
```

- `seq` — a monotonically increasing sequence number. On boot we pick the valid
  slot with the **highest** `seq`.
- `len` — the `.pmem` length this snapshot was taken with. If it doesn't match
  the current firmware's `.pmem` size (e.g. you rebuilt with a different
  benchmark), the slot is treated as invalid → safe cold start.
- `magic` — written last; its presence marks the slot complete.

`LAST_SEQ` and `NEXT_SLOT_IS_B` are *volatile* statics (plain `static mut`, not
in `.pmem`): they reset on every boot and are re-derived from F-RAM in
`restore()`.

### 9.5 `restore()`

```rust
pub fn restore() -> bool {
    // read both slot headers; validate magic + len
    // pick the valid slot with the highest seq
    // spi_fram::read(base + OFF_DATA, &mut .pmem[..])   // FRAM → RAM
    // set LAST_SEQ and arrange to write the OTHER slot next
    // return true; or false if neither slot is valid (first-ever boot)
}
```

### 9.6 `checkpoint()`

```rust
pub fn checkpoint() {
    let saved = mask_interrupts();
    // invalidate target slot's magic
    // write seq, len, then the whole .pmem image, then magic LAST
    // flip LAST_SEQ / NEXT_SLOT_IS_B
    restore_interrupts(saved);
}
```

### 9.7 `on_boot()` and the boot counter

To make persistence **observable**, there's a persistent counter:

```rust
#[link_section = ".pmem"]
static mut BOOT_COUNT: u32 = 0;

pub fn on_boot(restored: bool) {
    BOOT_COUNT += 1;
    console_line("[PM] Boot #N (cold start | resumed from FRAM)");
    checkpoint();      // make the increment itself durable
}
```

Every power cycle, `BOOT_COUNT` climbs — proof the section survived.

---

## 10. The boot flow

This ties everything together. The reset vector points at `Reset` (in
`src/arch/cortex_m.rs`), which calls `__Reset`:

```
Reset
 └─ __Reset()
     ├─ board_init()          → stm32f407g::init()
     │                            ├─ spi_fram::init()      (SPI1 + FRAM up)
     │                            ├─ "=== STM32F407 IntOS boot ==="
     │                            └─ fram_self_test()      (RDID + RW test)
     ├─ init_ram()            → zero .bss, copy .data, then PM:
     │     ┌─ stm32f407g path ──────────────────────────────────────┐
     │     │  let restored = pm_persist::restore();                  │
     │     │  if !restored { copy .pmem from flash image (_sipmem) } │
     │     │  pm_persist::on_boot(restored);  // bump+print+checkpoint│
     │     └────────────────────────────────────────────────────────┘
     └─ recover_and_boot()    (src/arch.rs)
           ├─ increase_generation()       (CURRENT_GENERATION is in .pmem)
           ├─ recover()                   (roll back in-flight txns via journals)
           └─ run_boot_sequence()
                 └─ idempotent_boot(|| { heap::init(); create_idle_task();
                                         main();  /* registers benchmark */ })
                 └─ start_kernel()        (start scheduler / SysTick)
```

**The clever part:** because we restore the *entire* `.pmem` before
`recover_and_boot()` runs, a cold reset on this board behaves exactly like a
**warm NVM reboot** on the MSP430/Apollo boards:

- `idempotent_boot` checks `FIRST_BOOT_DONE` (a PM bool). On a warm boot it's
  already `true`, so `heap::init`, `create_idle_task`, and `main()` are **not**
  re-run — no double initialization, no duplicate task registration.
- `recover()` uses the restored journals to roll back any transaction that was
  mid-flight when power was lost.

On a genuine first boot, F-RAM has no valid slot → `restore()` returns `false` →
`.pmem` is seeded from the flash image → `FIRST_BOOT_DONE` is `false` → the full
init runs once.

### Where the checkpoint hook lives

In `src/transaction.rs`, `Transaction::commit()` clears the journal and then:

```rust
#[cfg(board = "stm32f407g")]
crate::board::stm32f407g::pm_persist::checkpoint();
```

So after every top-level transaction commit, the freshly-committed `.pmem` image
is pushed to F-RAM.

---

## 11. Per-board constants

Several files have **per-board constant tables** that explicitly enumerate each
board with no fallback, so a new board must be added to each. We added
`#[cfg(board = "stm32f407g")]` arms (using the QEMU values, consistent with our
memory budget):

- `src/util.rs` — `benchmark_clock()` returns the DWT cycle counter
  (`arch::arch_get_cycle_cnt()`), same as the Apollo4 (it's a real Cortex-M4).
- `src/benchmarks/microbench/kvstore.rs` — `INSERT_NUM = 20`
- `src/benchmarks/microbench/microbench_baseline/kvstore.rs` — `INSERT_NUM = 20`
- `src/benchmarks/riotbench/etl.rs` — `TASK_STORE_PMEM_SZ = 800`
- `src/benchmarks/microbench/periodic_sensing.rs` — `BENCH_TIME = 9000`
  (only under the `power_failure` feature)

Without these, the build fails with "cannot find value …" because no constant is
defined for the new board.

---

## 12. How to build, flash, and debug

### 12.1 Prerequisites (Debian/Ubuntu)

```bash
sudo apt install gcc-arm-none-eabi openocd
# 'screen' for serial; only needed if you use the UART console instead of semihosting
```

### 12.2 Build

```bash
python3 compile.py --board stm32f407g --bench kv
```

Output ELF (cargo names the binary `intos`):

```
target/thumbv7em-none-eabihf/release/intos
```

Available `--bench` values include `kv`, `sense`, `em`, `mq`, `dnn`, `bc`, `ar`,
`etl`, `pred`, `stats`, `train` (and their `_base` variants).

### 12.3 Flash + run with semihosting (one command)

> The on-board probe is **ST-LINK/V2.1**; on OpenOCD 0.10 the generic
> `board/stm32f4discovery.cfg` selects the older V2 interface, so pass the V2.1
> interface explicitly. `sudo` is used because there are no udev rules installed
> (see §12.4 to remove the need for sudo).

```bash
sudo openocd -f interface/stlink-v2-1.cfg -f target/stm32f4x.cfg \
  -c "program target/thumbv7em-none-eabihf/release/intos verify" \
  -c "arm semihosting enable" \
  -c "reset run"
```

**Order matters:** program → enable semihosting → `reset run`. If the core ran
before semihosting was enabled, the first print (`BKPT 0xAB`) would fault.
OpenOCD stays attached and the console streams into that terminal. **Ctrl-C** to
stop.

Notes:
- OpenOCD reads the **ELF directly** — no `objcopy`/`.bin` step needed.
- Flash origin is `0x08000000` (from the linker script).

### 12.4 (Optional) Remove the need for `sudo`

Install a udev rule for the ST-LINK and the USB-UART:

```
# /etc/udev/rules.d/49-stlinkv2-1.rules
SUBSYSTEM=="usb", ATTRS{idVendor}=="0483", ATTRS{idProduct}=="374b", \
    MODE="0660", GROUP="plugdev", TAG+="uaccess"
```

```bash
sudo udevadm control --reload-rules && sudo udevadm trigger
# add yourself to dialout if you use the UART adapter:
sudo usermod -aG dialout $USER     # then log out/in
```

### 12.5 (Optional) UART console instead of semihosting

If you prefer true standalone serial: switch the console back to UART (§7.1),
wire **PA2 → adapter RX**, **GND → GND**, and:

```bash
sudo screen /dev/ttyUSB0 115200      # 8N1; exit: Ctrl-A then K then y
```

---

## 13. Testing persistence

The point of the F-RAM is that `.pmem` survives **real power loss**. To test:

1. Flash and run (§12.3). On the **first** boot you'll see:
   ```
   === STM32F407 IntOS boot ===
   FRAM self-test: PASS
   [PM] Boot #1 (cold start)
   ... benchmark runs ...
   ```
2. **Ctrl-C** OpenOCD.
3. **Physically unplug the board's USB.** This is essential — an OpenOCD
   `reset run` does **not** lose RAM, so it won't exercise the restore path.
4. Replug and re-run the same OpenOCD command. Now you'll see:
   ```
   [PM] Boot #2 (resumed from FRAM)
   ```
5. Repeat: the counter climbs `#2`, `#3`, `#4`… across real power cycles. That
   monotonic counter is the proof PM was restored from F-RAM.

You can also inject simulated power failures during a run with
`--fail --pf_freq <e.g. 1ms>` (see the main README), though that path resets in
software and is primarily for exercising the recovery logic.

---

## 14. Known limitations & next steps

### 14.1 Performance (the current "A1" strategy)

We currently snapshot the **entire** `.pmem` section (~21 KB) on **every**
top-level commit. At a 4 MHz SPI clock that's ~50–80 ms per commit, and
benchmarks commit frequently — measured ~**6,000× slowdown** on `kv`
(20,495 → ~124,620,016 worker cycles). Correct, but slow.

**Next step — "A2" dirty-range checkpointing.** The journal already records every
modified PM address. We can track the **min/max offset** touched since the last
checkpoint and write only that sub-range to F-RAM. Most commits touch a few
dozen bytes, so this should recover the bulk of the lost performance with the
same durability guarantee.

### 14.2 Other open items

- **Clock tree:** we run on the 16 MHz HSI (no PLL). The UART `BRR` and SPI
  divisor assume this; reconfiguring the PLL means recomputing both.
- **CCM RAM** (64 KB at `0x10000000`) is unused.
- **Idempotent / baseline linker variants** (`_nvm.x`, `_sram.x` for
  `--idem`/`--base`/`--sram_base`) were **not** created — only the normal build
  is wired up for this board.
- **`.checkpoint_meta`** section exists in the linker script (copied from QEMU)
  but is unused in the current codebase, so it is not snapshotted.

---

## 15. File-by-file summary

### New files

| File | What it is |
|---|---|
| `link_scripts/link_stm32f407g.x` | STM32F407 memory map + section layout |
| `src/board/stm32f407g/mod.rs` | board entry, console routing, memory constants, FRAM self-test |
| `src/board/stm32f407g/uart.rs` | USART2 (PA2) serial console — optional |
| `src/board/stm32f407g/spi_fram.rs` | SPI1 driver for CY15B108QI F-RAM |
| `src/board/stm32f407g/pm_persist.rs` | `.pmem` ↔ F-RAM snapshot/restore (double-buffered) |
| `doc/STM32F407G_PORT.md` | this document |

### Modified files

| File | Change |
|---|---|
| `compile.py` | add `stm32f407g` to `--board` choices |
| `build.rs` | linker script + `cfg(board="stm32f407g")` + `cfg(armv7em)` |
| `src/board/mod.rs` | 6 dispatch arms for the new board |
| `src/util.rs` | `benchmark_clock()` arm (DWT cycle counter) |
| `src/arch/cortex_m.rs` | `init_ram()`: restore `.pmem` from F-RAM, else flash; call `on_boot()` |
| `src/transaction.rs` | `Transaction::commit()`: checkpoint to F-RAM after commit |
| `src/benchmarks/microbench/kvstore.rs` | `INSERT_NUM` arm |
| `src/benchmarks/microbench/microbench_baseline/kvstore.rs` | `INSERT_NUM` arm |
| `src/benchmarks/riotbench/etl.rs` | `TASK_STORE_PMEM_SZ` arm |
| `src/benchmarks/microbench/periodic_sensing.rs` | `BENCH_TIME` arm |

---

*Questions to test your understanding (answers are all in this doc):*
1. Why can't we point `.pmem` directly at the SPI F-RAM the way the MSP430 points
   it at on-chip FRAM?
2. Why does a snapshot taken *in the middle* of a transaction still produce a
   recoverable image?
3. Why do we mask interrupts with raw `BASEPRI` instead of
   `critical::with_no_interrupt`?
4. Why is the validity `magic` written **last**, and why are there **two** slots?
5. On a warm boot, why doesn't `main()` re-register the benchmark task?
