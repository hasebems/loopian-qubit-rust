use crate::constants::*;
use crate::shared::SETTING_MODE;
use core::f32::consts::PI;
use libm::sinf;
use portable_atomic::Ordering;
use smart_leds::RGBW;

/// タッチ位置の白の明るさの最大（Expression が 127 のときの、指の中心の LED）
const TOUCH_WHITE_MAX: f32 = 220.0;

/// Expression（0〜127）から、指の中心の LED の白の明るさを決める。LED の値と見た目の明るさは比例せず、
/// 比例させると大きい側の違いが見えにくいので、2 乗にする（60 で約 49、100 で約 136、127 で 220）
fn touch_white(expression: u8) -> f32 {
    let x = expression.min(127) as f32 / 127.0;
    TOUCH_WHITE_MAX * x * x
}

pub struct RingLed {
    counter: u32, // 色の変化のためのカウンター
}

impl RingLed {
    pub fn new() -> Self {
        Self { counter: 0 }
    }

    pub fn render(
        &mut self,
        data: &mut [RGBW<u8>; NUM_LEDS],
        touchkey_state: &[Option<f32>; MAX_TOUCH_POINTS],
        expressions: &[u8; MAX_TOUCH_POINTS], // 指毎の Expression（発音中でなければ 0）
        rxkey_bits: &[u32; RINGLED_RX_WORDS],
    ) {
        let num_leds_f = NUM_LEDS as f32;
        let time_sec = self.counter as f32 * 0.02; // ringled_task is updated every 20ms
        let phase = 0.5 * PI * time_sec; // 0.5pi rad/s
        let color_phase = 0.2 * PI * time_sec; // 10s color cycle for background tint
        let background_tint_r = ((sinf(color_phase) + 1.0) * 0.5).clamp(0.0, 1.0);
        let background_tint_g =
            ((sinf(color_phase + (2.0 * PI / 3.0)) + 1.0) * 0.5).clamp(0.0, 1.0);
        let background_tint_b =
            ((sinf(color_phase + (4.0 * PI / 3.0)) + 1.0) * 0.5).clamp(0.0, 1.0);
        let work_mode_display = SETTING_MODE.load(Ordering::Relaxed);
        let setting_blink_on = (self.counter / 25).is_multiple_of(2);

        for (i, led) in data.iter_mut().enumerate().take(NUM_LEDS) {
            let source_pos = i as f32;
            let led_angle = (i as f32 / num_leds_f) * 2.0 * PI;

            // 8x finer spatial wave and darker output for NeoPixel brightness perception.
            let wave = (sinf(led_angle * 8.0 - phase) + 1.0) * 0.5;
            let wave_shaped = wave * wave;

            // Make the dark part clearly off instead of keeping a constant floor brightness.
            let background_level = ((wave_shaped - 0.18) / 0.82).clamp(0.0, 1.0);
            let white = (background_level * 20.0).clamp(0.0, 255.0) as u8;
            let mut white_out = 0u8;

            let mut r = 0u8;
            let mut g = 0u8;
            let mut b = 0u8;

            if !work_mode_display {
                // タッチ位置: 前後 3 LED を白色 LED（RGBW の W）で光らせる（circular wrap）。
                // 2026-11-21 にマゼンタ（R+B）から白色 LED に変えた（ユーザー）。
                // 2026-12-19 に、明るさを指毎の Expression に連動させた（ユーザー）。音が出るまでは光らない
                for (touch, &expression) in touchkey_state.iter().zip(expressions) {
                    let Some(touch) = touch else { continue };
                    let mut dist = (*touch - source_pos).abs();
                    dist = dist.min(num_leds_f - dist);
                    if dist <= 3.0 {
                        let intensity = 1.0 - dist / 3.0;
                        let level = (touch_white(expression) * intensity * intensity) as u8;
                        white_out = white_out.saturating_add(level);
                    }
                }

                // rx key: only this LED lights cyan
                if ((rxkey_bits[i / 32] >> (i % 32)) & 1) != 0 {
                    g = g.saturating_add(120);
                    b = b.saturating_add(180);
                }

                if white > 0 && white_out == 0 && r == 0 && g == 0 && b == 0 {
                    let tint_strength = background_level * 14.0;
                    r = (background_tint_r * tint_strength).clamp(0.0, 255.0) as u8;
                    g = (background_tint_g * tint_strength).clamp(0.0, 255.0) as u8;
                    b = (background_tint_b * tint_strength).clamp(0.0, 255.0) as u8;
                }
            } else {
                white_out = if setting_blink_on && i % 6 == 0 {
                    24
                } else {
                    0
                };
            }

            *led = RGBW {
                r,
                g,
                b,
                a: smart_leds::White(white_out),
            };
        }
        self.counter = self.counter.wrapping_add(1);
    }
}
