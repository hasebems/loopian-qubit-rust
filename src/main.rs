//  Created by Hasebe Masahiko on 2026/02/11.
//  Copyright (c) 2026 Hasebe Masahiko.
//  Released under the MIT license
//  https://opensource.org/licenses/mit-license.php
//
#![no_std]
#![no_main]

mod constants;
#[cfg(feature = "debug_stream")]
mod debug_protocol;
mod devices;
mod error;
mod shared;
mod tasks;
mod touch;
mod ui;

use cortex_m::asm;
use static_cell::StaticCell;

use embassy_executor::Executor;
use embassy_rp::multicore::{Stack, spawn_core1};

use rp235x_hal::{self as hal};

use embassy_rp::adc::InterruptHandler as AdcInterruptHandler;
use embassy_rp::bind_interrupts;
use embassy_rp::dma::InterruptHandler as DmaInterruptHandler;
use embassy_rp::gpio::{Level, Output, Pull};
use embassy_rp::i2c::{Config as I2cConfig, I2c, InterruptHandler as I2cInterruptHandler};
use embassy_rp::peripherals::{DMA_CH0, DMA_CH1, I2C0, I2C1, PIO0, PIO1, USB};
use embassy_rp::pio::{InterruptHandler as PioInterruptHandler, Pio};
use embassy_rp::pio_programs::ws2812::PioWs2812Program;
use embassy_rp::usb::{Driver, InterruptHandler as UsbInterruptHandler};
use embassy_usb::class::midi::MidiClass;
use embassy_usb::{Builder, Config};

use crate::constants::*;
use crate::devices::pio_i2c::{PioI2c, PioI2cProgram};

bind_interrupts!(pub struct Irqs {
    ADC_IRQ_FIFO => AdcInterruptHandler;
    I2C0_IRQ => I2cInterruptHandler<I2C0>;
    I2C1_IRQ => I2cInterruptHandler<I2C1>;
    USBCTRL_IRQ => UsbInterruptHandler<USB>;
    PIO0_IRQ_0 => PioInterruptHandler<PIO0>;
    PIO1_IRQ_0 => PioInterruptHandler<PIO1>;
    DMA_IRQ_0 => DmaInterruptHandler<DMA_CH0>, DmaInterruptHandler<DMA_CH1>;
});

macro_rules! make_static {
    ($t:ty, $val:expr) => {{
        static STATIC_CELL: StaticCell<$t> = StaticCell::new();
        #[allow(unused_unsafe)]
        unsafe {
            STATIC_CELL.init($val)
        }
    }};
}

// パニックハンドラ: エラーコード PANIC (55) を書いて永久ループ
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    error::set(error::PANIC);
    loop {
        asm::nop();
    }
}

//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
//      Global static variables
//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
/// Tell the Boot ROM about our application
#[unsafe(link_section = ".start_block")]
#[used]
pub static IMAGE_DEF: hal::block::ImageDef = hal::block::ImageDef::secure_exe();

// Core1 stack
static mut CORE1_STACK: Stack<{ CORE1_STACK_SIZE }> = Stack::new();
static EXECUTOR0: StaticCell<embassy_executor::Executor> = StaticCell::new();
static EXECUTOR1: StaticCell<embassy_executor::Executor> = StaticCell::new();

//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
//      Main entry point
//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
#[cortex_m_rt::entry]
fn main() -> ! {
    let p = embassy_rp::init(Default::default());

    // LEDピン
    // XIAO RP系の内蔵LEDは Active Low 想定: High=消灯, Low=点灯
    let led = Output::new(p.PIN_25, Level::High);

    // ADC
    let (adc, adc_a1, adc_a2, adc_a3) = (
        embassy_rp::adc::Adc::new(p.ADC, Irqs, embassy_rp::adc::Config::default()),
        embassy_rp::adc::Channel::new_pin(p.PIN_26, Pull::None),
        embassy_rp::adc::Channel::new_pin(p.PIN_27, Pull::None),
        embassy_rp::adc::Channel::new_pin(p.PIN_28, Pull::None),
    );
    let adc_dma = embassy_rp::dma::Channel::new(p.DMA_CH1, Irqs);

    // USB Driver
    let driver = Driver::new(p.USB, Irqs);
    let mut config = Config::new(0x1209, 0x3691); // Vendor ID / Product ID
    config.manufacturer = Some("Kigakudoh");
    config.product = Some("Loopian::QUBIT");
    config.serial_number = Some("000000");
    config.max_power = 100;
    config.max_packet_size_0 = 64;
    // debug_stream: MIDI と CDC-ACM の複合デバイスにする（IAD を使う）
    #[cfg(feature = "debug_stream")]
    {
        config.composite_with_iads = true;
        config.device_class = 0xEF;
        config.device_sub_class = 0x02;
        config.device_protocol = 0x01;
    }

    // Buffers（CDC を加えるとディスクリプタが大きくなるので増やす）
    const DESC_BUF_SIZE: usize = if cfg!(feature = "debug_stream") {
        512
    } else {
        256
    };
    let config_descriptor = make_static!([u8; DESC_BUF_SIZE], [0; DESC_BUF_SIZE]);
    let bos_descriptor = make_static!([u8; DESC_BUF_SIZE], [0; DESC_BUF_SIZE]);
    let msos_descriptor = make_static!([u8; DESC_BUF_SIZE], [0; DESC_BUF_SIZE]);
    let control_buf = make_static!([u8; 64], [0; 64]);

    let mut builder = Builder::new(
        driver,
        config,
        config_descriptor,
        bos_descriptor,
        msos_descriptor,
        control_buf,
    );

    // Midi Class
    let class = MidiClass::new(&mut builder, 1, 1, 64);

    // CDC-ACM（デバッグ用の仮想シリアル）
    #[cfg(feature = "debug_stream")]
    let cdc = {
        use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
        let state = make_static!(State<'static>, State::new());
        CdcAcmClass::new(&mut builder, state, tasks::debug_stream::CDC_PACKET_SIZE)
    };

    // I2C（doc/hw96_firmware261114.md §1）
    // - I2C0 (SDA=GP0, SCL=GP1)・I2C1 (SDA=GP6, SCL=GP7): タッチセンサ（§5。etude・no_pca9544 では I2C1 だけ）。
    //   割り込みを Core1 で処理させるため、Core1 の中で生成する
    //   （embassy-rp は new_async を呼んだコアの NVIC で割り込みを有効にする）
    // - PIO の I2C (SDA=GP3, SCL=GP4): OLED とスイッチの PCF8574。Core0 の ui_task が使う
    let mut i2c_config = I2cConfig::default();
    i2c_config.frequency = 400_000;
    let (i2c0_peri, i2c0_scl, i2c0_sda) = (p.I2C0, p.PIN_1, p.PIN_0);
    let (i2c1_peri, i2c1_scl, i2c1_sda) = (p.I2C1, p.PIN_7, p.PIN_6);

    // PIO1 / OLED とスイッチの I2C。PIO0 は NeoPixel が使い、Common<PIO0> を ringled_task に渡すので、別の PIO にする。
    // PIO の割り込みは、Pio::new を呼んだ Core0 で処理される
    let Pio {
        common: mut pio1_common,
        sm0: pio1_sm0,
        irq_flags: pio1_irq_flags,
        irq0: pio1_irq0,
        ..
    } = Pio::new(p.PIO1, Irqs);
    let ui_i2c_program = PioI2cProgram::new(&mut pio1_common);
    let ui_i2c = PioI2c::new(
        &mut pio1_common,
        pio1_sm0,
        pio1_irq0,
        pio1_irq_flags,
        p.PIN_3,
        p.PIN_4,
        &ui_i2c_program,
        400_000,
    );

    // PIO / Neopixel
    let Pio {
        mut common, sm0, ..
    } = Pio::new(p.PIO0, Irqs);
    let ws2812_program = make_static!(
        PioWs2812Program<'static, PIO0>,
        PioWs2812Program::new(&mut common)
    );

    // Core1起動
    spawn_core1(
        p.CORE1,
        unsafe { &mut *core::ptr::addr_of_mut!(CORE1_STACK) },
        move || {
            // I2C0・I2C1 はここ（Core1）で生成し、割り込みを Core1 で処理させる
            let i2c0 = I2c::new_async(i2c0_peri, i2c0_scl, i2c0_sda, Irqs, i2c_config);
            let i2c1 = I2c::new_async(i2c1_peri, i2c1_scl, i2c1_sda, Irqs, i2c_config);
            let executor1 = EXECUTOR1.init(Executor::new());
            executor1.run(|spawner| match tasks::touch::touch_task(i2c0, i2c1) {
                Ok(token) => spawner.spawn(token),
                Err(_) => error::set(error::SPAWN_TOUCH),
            });
        },
    );

    let usb = builder.build();
    let (sender, receiver) = class.split();

    // Core0もExecutorを回す（必須）
    let executor0 = EXECUTOR0.init(Executor::new());
    executor0.run(|spawner| {
        match tasks::midi::midi_tx_task(sender) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_USB_MIDI),
        }
        match usb_task(usb) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_USB_MIDI),
        }
        match tasks::midi::midi_rx_task(receiver) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_USB_MIDI),
        }
        match tasks::ringled::ringled_task(common, sm0, p.DMA_CH0, p.PIN_5, ws2812_program) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_RINGLED),
        }
        match tasks::pressure::pressure_task(adc, adc_a1, adc_a2, adc_a3, adc_dma) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_PRESSURE),
        }
        match tasks::ui::ui_task(ui_i2c) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_UI),
        }
        match tasks::status_led::status_led_task(led) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_STATUS_LED),
        }
        #[cfg(feature = "debug_stream")]
        match tasks::debug_stream::debug_stream_task(cdc) {
            Ok(token) => spawner.spawn(token),
            Err(_) => error::set(error::SPAWN_DEBUG_STREAM),
        }
    });
}

//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
//      USB Task: USBデバイスの処理
//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
#[embassy_executor::task]
async fn usb_task(mut usb: embassy_usb::UsbDevice<'static, Driver<'static, USB>>) {
    usb.run().await;
}

/// Program metadata for `picotool info`
#[unsafe(link_section = ".bi_entries")]
#[used]
pub static PICOTOOL_ENTRIES: [rp235x_hal::binary_info::EntryAddr; 5] = [
    rp235x_hal::binary_info::rp_cargo_bin_name!(),
    rp235x_hal::binary_info::rp_cargo_version!(),
    rp235x_hal::binary_info::rp_program_description!(c"Loopian::QUBIT"),
    rp235x_hal::binary_info::rp_cargo_homepage_url!(),
    rp235x_hal::binary_info::rp_program_build_attribute!(),
];
// End of file
