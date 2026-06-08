pub mod pm_persist;
pub mod spi_fram;
pub mod uart;

/// Console output. We use ARM semihosting (over SWD via the on-board ST-LINK)
/// rather than USART2, so no external USB-UART adapter is needed -- output
/// shows up in the OpenOCD/GDB session that is already attached for flashing.
/// (The `uart` module is kept for boards wired to a serial adapter; to use it
/// instead, route these helpers to `uart::hprint`/`uart::hprintln` and call
/// `uart::init()` in `init()`.)
///
/// NB: semihosting halts the core at each call until the debugger services it,
/// so the firmware only runs while OpenOCD is attached with semihosting enabled.
fn console(args: core::fmt::Arguments) {
    #[cfg(target_arch = "arm")]
    {
        let _ = cortex_m_semihosting::hprint!("{}", args);
    }
}
fn console_line(args: core::fmt::Arguments) {
    #[cfg(target_arch = "arm")]
    {
        let _ = cortex_m_semihosting::hprintln!("{}", args);
    }
}

pub(super) fn stm32_hprintln(args: core::fmt::Arguments) {
    console_line(args);
}
pub(super) fn stm32_hprint(args: core::fmt::Arguments) {
    console(args);
}

/// Board-specific initialization.
///
/// The STM32F407 boots on the 16 MHz HSI oscillator by default, which already
/// clocks the SysTick core timer, so no extra clock setup is required for
/// functional evaluation. We bring up SPI1 + the external CY15B108QI FRAM and
/// run a boot-time connectivity test whose result is printed on the console.
pub fn init() {
    spi_fram::init();
    console_line(format_args!("\n=== STM32F407 IntOS boot ==="));
    // One-time FRAM wipe (feature-gated): runs before `restore()` in init_ram,
    // forcing the next boot to be a cold start so BOOT_COUNT restarts at 1.
    #[cfg(feature = "fram_wipe")]
    pm_persist::wipe_slots();
    fram_self_test();
}

fn fram_self_test() {
    let mut id = [0u8; 9];
    spi_fram::rdid(&mut id);
    console_line(format_args!(
        "FRAM RDID: {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
        id[0], id[1], id[2], id[3], id[4], id[5], id[6], id[7], id[8]
    ));
    if id.iter().all(|&b| b == 0x00) || id.iter().all(|&b| b == 0xff) {
        console_line(format_args!(
            "FRAM: RDID is all 0x{:02x} -- check MISO/SCK/CS/power wiring",
            id[0]
        ));
        return;
    }

    let pattern: [u8; 16] = [
        0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE,
        0xF0,
    ];
    let mut all_ok = true;
    // 0x000000 and 0x0FFFF0 differ in every address byte, so a stuck/floating
    // address line on A0-A19 shows up as a failure at exactly one of them.
    for &addr in &[0x00_0000u32, 0x0F_FFF0u32] {
        let mut orig = [0u8; 16];
        let mut readback = [0u8; 16];
        spi_fram::read(addr, &mut orig);
        spi_fram::write(addr, &pattern);
        spi_fram::read(addr, &mut readback);
        spi_fram::write(addr, &orig); // restore so we don't corrupt PM
        if readback == pattern {
            console_line(format_args!("FRAM @ {:#08x}: OK", addr));
        } else {
            all_ok = false;
            console_line(format_args!(
                "FRAM @ {:#08x}: FAIL  got [{:02x} {:02x} .. {:02x} {:02x}]",
                addr, readback[0], readback[1], readback[14], readback[15]
            ));
        }
    }
    console_line(format_args!(
        "FRAM self-test: {}",
        if all_ok { "PASS" } else { "FAIL" }
    ));
}

pub(super) const HEAP_SIZE: usize = 8;
pub(super) const PM_HEAP_SIZE_PER_TASK: usize = 800;
pub(super) const BOOT_PM_HEAP_SIZE: usize = 1024;
pub(super) const PM_JOURNAL_SIZE: usize = 1024;
pub(super) const STACK_SIZE: usize = 1024;
pub(super) const TASK_NUM_LIMIT: usize = 6;
pub const PM_HEAP_SIZE: usize = PM_HEAP_SIZE_PER_TASK * (crate::task::TASK_NUM_LIMIT - 1);

#[cfg(not(feature = "power_failure"))]
pub const CLK_RELOAD_VALUE: u32 = 0x000f_ffff;
#[cfg(feature = "power_failure")]
pub const CLK_RELOAD_VALUE: u32 = 0xffff;
#[cfg(feature = "power_failure")]
pub const POWER_FAILURE_CYCLE: u32 = 0xffff;
#[cfg(feature = "power_failure")]
pub const CTX_SWITCH_CYCLE: u32 = 0xfffff;
