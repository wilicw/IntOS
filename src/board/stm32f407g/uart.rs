//! Minimal USART2 console backend for the STM32F407.
//!
//! USART2 lives on APB1 and its pins PA2 (TX) / PA3 (RX) are broken out on the
//! STM32F4-Discovery headers. Only TX is configured here -- enough to view the
//! kernel/application debug output with any USB-to-serial adapter (the on-board
//! ST-LINK does not provide a virtual COM port).
//!
//! Wiring:  board PA2 -> adapter RX,  board GND -> adapter GND.
//! Serial settings: 115200 baud, 8 data bits, no parity, 1 stop bit (8N1).

use core::fmt::{self, Write};
use volatile_register::RW;

const RCC_BASE: u32 = 0x4002_3800;
const GPIOA_BASE: u32 = 0x4002_0000;
const USART2_BASE: u32 = 0x4000_4400;

// RCC register word offsets and the enable bits we need.
const RCC_AHB1ENR: usize = 0x30 / 4;
const RCC_APB1ENR: usize = 0x40 / 4;
const RCC_GPIOAEN: u32 = 1 << 0; // AHB1ENR: GPIOA port clock
const RCC_USART2EN: u32 = 1 << 17; // APB1ENR: USART2 peripheral clock

// GPIOA register word offsets.
const GPIO_MODER: usize = 0x00 / 4;
const GPIO_AFRL: usize = 0x20 / 4;

// USART status / control bits.
const USART_SR_TXE: u32 = 1 << 7; // transmit data register empty
const USART_CR1_TE: u32 = 1 << 3; // transmitter enable
const USART_CR1_UE: u32 = 1 << 13; // USART enable

/// BRR value for 115200 baud assuming PCLK1 = 16 MHz (the HSI default, no PLL --
/// see `init()` in the parent module). USARTDIV = 16e6 / (16 * 115200) = 8.68,
/// so mantissa = 8, fraction = round(0.68 * 16) = 11. Recompute this if you
/// reconfigure the clock tree.
const USART_BRR_115200_AT_16MHZ: u32 = (8 << 4) | 11;

#[repr(C)]
struct Rcc {
    regs: [RW<u32>; 0x90 / 4],
}
#[repr(C)]
struct Gpio {
    regs: [RW<u32>; 0x28 / 4],
}
#[repr(C)]
struct Usart {
    sr: RW<u32>,   // 0x00 status
    dr: RW<u32>,   // 0x04 data
    brr: RW<u32>,  // 0x08 baud rate
    cr1: RW<u32>,  // 0x0C control 1
    cr2: RW<u32>,  // 0x10 control 2
    cr3: RW<u32>,  // 0x14 control 3
    gtpr: RW<u32>, // 0x18 guard time / prescaler
}

fn rcc() -> &'static mut Rcc {
    unsafe { &mut *(RCC_BASE as *mut Rcc) }
}
fn gpioa() -> &'static mut Gpio {
    unsafe { &mut *(GPIOA_BASE as *mut Gpio) }
}
fn usart2() -> &'static mut Usart {
    unsafe { &mut *(USART2_BASE as *mut Usart) }
}

/// Configure USART2 TX on PA2 for 115200 8N1 console output.
pub fn init() {
    let rcc = rcc();
    let gpioa = gpioa();
    let usart = usart2();
    unsafe {
        // 1. Clock the GPIOA port and the USART2 peripheral.
        rcc.regs[RCC_AHB1ENR].modify(|v| v | RCC_GPIOAEN);
        rcc.regs[RCC_APB1ENR].modify(|v| v | RCC_USART2EN);

        // 2. Put PA2 into alternate-function mode (MODER field = 0b10).
        gpioa.regs[GPIO_MODER].modify(|v| (v & !(0b11 << 4)) | (0b10 << 4));
        // 3. Select AF7 (USART2) for PA2 in the low alternate-function register.
        gpioa.regs[GPIO_AFRL].modify(|v| (v & !(0xf << 8)) | (7 << 8));

        // 4. Program the baud rate, then enable the USART and its transmitter.
        usart.brr.write(USART_BRR_115200_AT_16MHZ);
        usart.cr1.write(USART_CR1_UE | USART_CR1_TE);
    }
}

/// Block until the transmit register is free, then push one byte.
fn putc(byte: u8) {
    let usart = usart2();
    while usart.sr.read() & USART_SR_TXE == 0 {}
    unsafe { usart.dr.write(byte as u32) }
}

struct UartWriter;
impl Write for UartWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            // Translate bare LF into CRLF so serial terminals render cleanly.
            if b == b'\n' {
                putc(b'\r');
            }
            putc(b);
        }
        Ok(())
    }
}

pub fn hprint(args: core::fmt::Arguments) {
    let mut w = UartWriter;
    let _ = w.write_fmt(args);
}

pub fn hprintln(args: core::fmt::Arguments) {
    let mut w = UartWriter;
    let _ = w.write_fmt(args);
    let _ = w.write_str("\n");
}
