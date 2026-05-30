//! SPI1 driver for the Infineon/Cypress CY15B108QI 8 Mbit serial F-RAM.
//!
//! Wiring (STM32F4-Discovery):
//!   PA5 = SPI1_SCK  (AF5)        FRAM pin 6 SCK
//!   PA6 = SPI1_MISO (AF5)        FRAM pin 2 SO
//!   PA7 = SPI1_MOSI (AF5)        FRAM pin 5 SI
//!   PB0 = CS# (GPIO out, sw)     FRAM pin 1 CS#
//!   3V  -> FRAM VDD (8), WP# (3), HOLD# (7), 10k pull-up to CS#
//!   GND -> FRAM VSS (4)
//!
//! Bus runs at PCLK2/4 = 4 MHz on the HSI default; FRAM is rated 20 MHz so
//! we can raise this later. Mode 0, MSB first, 8-bit frames, software NSS.

use core::ptr;
use volatile_register::RW;

const RCC_BASE: u32 = 0x4002_3800;
const GPIOA_BASE: u32 = 0x4002_0000;
const GPIOB_BASE: u32 = 0x4002_0400;
const SPI1_BASE: u32 = 0x4001_3000;

const RCC_AHB1ENR_GPIOAEN: u32 = 1 << 0;
const RCC_AHB1ENR_GPIOBEN: u32 = 1 << 1;
const RCC_APB2ENR_SPI1EN: u32 = 1 << 12;

const SPI_SR_RXNE: u32 = 1 << 0;
const SPI_SR_TXE: u32 = 1 << 1;

const SPI_CR1_MSTR: u32 = 1 << 2;
const SPI_CR1_BR_DIV4: u32 = 0b001 << 3;
const SPI_CR1_SPE: u32 = 1 << 6;
const SPI_CR1_SSI: u32 = 1 << 8;
const SPI_CR1_SSM: u32 = 1 << 9;

const CMD_WREN: u8 = 0x06;
const CMD_READ: u8 = 0x03;
const CMD_WRITE: u8 = 0x02;
const CMD_RDID: u8 = 0x9F;

#[repr(C)]
struct Rcc {
    cr: RW<u32>,
    pllcfgr: RW<u32>,
    cfgr: RW<u32>,
    cir: RW<u32>,
    ahb1rstr: RW<u32>,
    ahb2rstr: RW<u32>,
    ahb3rstr: RW<u32>,
    _r0: RW<u32>,
    apb1rstr: RW<u32>,
    apb2rstr: RW<u32>,
    _r1: [RW<u32>; 2],
    ahb1enr: RW<u32>, // 0x30
    ahb2enr: RW<u32>,
    ahb3enr: RW<u32>,
    _r2: RW<u32>,
    apb1enr: RW<u32>, // 0x40
    apb2enr: RW<u32>, // 0x44
}

#[repr(C)]
struct Gpio {
    moder: RW<u32>,
    otyper: RW<u32>,
    ospeedr: RW<u32>,
    pupdr: RW<u32>,
    idr: RW<u32>,
    odr: RW<u32>,
    bsrr: RW<u32>,
    lckr: RW<u32>,
    afrl: RW<u32>,
    afrh: RW<u32>,
}

#[repr(C)]
struct Spi {
    cr1: RW<u32>,
    cr2: RW<u32>,
    sr: RW<u32>,
    dr: RW<u32>,
}

fn rcc() -> &'static mut Rcc {
    unsafe { &mut *(RCC_BASE as *mut Rcc) }
}
fn gpioa() -> &'static mut Gpio {
    unsafe { &mut *(GPIOA_BASE as *mut Gpio) }
}
fn gpiob() -> &'static mut Gpio {
    unsafe { &mut *(GPIOB_BASE as *mut Gpio) }
}
fn spi1() -> &'static mut Spi {
    unsafe { &mut *(SPI1_BASE as *mut Spi) }
}

fn cs_low() {
    // PB0: BSRR bit 16 = reset (drive low)
    unsafe { gpiob().bsrr.write(1 << 16) }
}
fn cs_high() {
    // PB0: BSRR bit 0 = set (drive high)
    unsafe { gpiob().bsrr.write(1 << 0) }
}

/// Push one byte to MOSI and capture the byte clocked in on MISO.
/// Byte access to DR is required when DFF=0 (RM0090 ยง28.5.1).
fn xfer(b: u8) -> u8 {
    let s = spi1();
    while s.sr.read() & SPI_SR_TXE == 0 {}
    let dr = &s.dr as *const RW<u32> as *mut u8;
    unsafe { ptr::write_volatile(dr, b) };
    while s.sr.read() & SPI_SR_RXNE == 0 {}
    unsafe { ptr::read_volatile(dr) }
}

pub fn init() {
    let rcc = rcc();
    let a = gpioa();
    let b = gpiob();
    let s = spi1();
    unsafe {
        rcc.ahb1enr
            .modify(|v| v | RCC_AHB1ENR_GPIOAEN | RCC_AHB1ENR_GPIOBEN);
        rcc.apb2enr.modify(|v| v | RCC_APB2ENR_SPI1EN);

        // PA5/6/7 -> alternate function (MODER=0b10), high speed, AF5.
        a.moder.modify(|v| {
            let mask = (0b11 << 10) | (0b11 << 12) | (0b11 << 14);
            let set = (0b10 << 10) | (0b10 << 12) | (0b10 << 14);
            (v & !mask) | set
        });
        a.ospeedr.modify(|v| {
            let mask = (0b11 << 10) | (0b11 << 12) | (0b11 << 14);
            let set = (0b11 << 10) | (0b11 << 12) | (0b11 << 14);
            (v & !mask) | set
        });
        a.afrl.modify(|v| {
            let mask = (0xf << 20) | (0xf << 24) | (0xf << 28);
            let set = (5 << 20) | (5 << 24) | (5 << 28);
            (v & !mask) | set
        });

        // PB0 -> push-pull output, high speed, idle high (CS deasserted).
        b.moder.modify(|v| (v & !0b11) | 0b01);
        b.ospeedr.modify(|v| (v & !0b11) | 0b11);
        b.bsrr.write(1 << 0);

        // SPI1: master, mode 0, 8-bit, software NSS held high, /4 baud, enable.
        s.cr1.write(
            SPI_CR1_SSM | SPI_CR1_SSI | SPI_CR1_MSTR | SPI_CR1_BR_DIV4 | SPI_CR1_SPE,
        );
    }
}

fn wren() {
    cs_low();
    xfer(CMD_WREN);
    cs_high();
}

/// Read `buf.len()` bytes starting at `addr` using one burst transaction.
pub fn read(addr: u32, buf: &mut [u8]) {
    cs_low();
    xfer(CMD_READ);
    xfer((addr >> 16) as u8);
    xfer((addr >> 8) as u8);
    xfer(addr as u8);
    for b in buf.iter_mut() {
        *b = xfer(0xff);
    }
    cs_high();
}

/// Write `buf` starting at `addr` using one burst transaction (auto-increment).
pub fn write(addr: u32, buf: &[u8]) {
    wren();
    cs_low();
    xfer(CMD_WRITE);
    xfer((addr >> 16) as u8);
    xfer((addr >> 8) as u8);
    xfer(addr as u8);
    for &b in buf {
        xfer(b);
    }
    cs_high();
}

/// JEDEC RDID (0x9F) - reads up to 9 bytes of manufacturer/device ID.
pub fn rdid(buf: &mut [u8]) {
    cs_low();
    xfer(CMD_RDID);
    for b in buf.iter_mut() {
        *b = xfer(0xff);
    }
    cs_high();
}
