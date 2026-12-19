use embassy_futures::join::join;
use embassy_time::{Duration, Instant, with_timeout};
use embedded_hal_async::i2c::I2c;
use portable_atomic::Ordering;

use crate::constants;
use crate::devices::{at42qt, pca9544};
use crate::shared::{I2C0_STAT, I2C1_STAT, I2cBusStat, TimeStat};

/// I2C の通信 1 回の結果を診断値に記録する: 成功なら時間（µs）、失敗なら回数（OLED の I2C 診断ページ）
fn record_i2c(bus: &I2cBusStat, time: &TimeStat, start: Instant, ok: bool) {
    if ok {
        time.record(start.elapsed().as_micros() as u32);
    } else {
        bus.fail_count.fetch_add(1, Ordering::Relaxed);
    }
}

/// 全キーの生値（Key Signal）を読む。基準値の管理・ノイズ除去は touch_algo が行う（doc/touch_baseline.md §3.11）
pub struct ReadTouch {
    raw_value: [u16; constants::TOTAL_QT_KEYS],
    valid: u128, // 最後のスキャンの読み取り成功フラグ（1 bit / キー）
}

impl ReadTouch {
    const CH_CONVERSION: [u8; 4] = [0, 1, 2, 3];
    const AT42_READ_TIMEOUT_MS: u64 = 2;
    // スキャン中の PCA9544 の切替・切断。バスが固まっても touch_task を止めないため
    const PCA_TIMEOUT_MS: u64 = 2;
    const INIT_I2C_TIMEOUT_MS: u64 = 3;
    // 前回の値とこれ以上違えば、そのキーだけ読み直す。
    // AT42QT1070 は 16bit の値の 2 バイトをまとめて固定しないので、上位を読んでから下位を読むまでの間に
    // チップが値を更新し、256 の境目をまたぐと、約 ±256 ずれた値が読める（hi/lo ずれ。データシート 4.3.2 の Note）。
    // 次の更新は 8ms 後なので、すぐに読み直せば正しい値が得られる。本当に大きく変化したときは
    // 同じ値が読めるだけで害は無い。ずれは 256 前後なので、それより少し小さくする
    const HI_LO_REREAD_DIFF: u16 = 220;

    pub fn new() -> Self {
        Self {
            raw_value: [0u16; constants::TOTAL_QT_KEYS],
            valid: 0,
        }
    }

    /// 2 系統のバスのセンサーを同時に初期化する。1 つでも失敗したら false
    pub async fn init_touch_sensors<B0: I2c, B1: I2c>(
        pca: &pca9544::Pca9544,
        at42: &at42qt::At42Qt1070,
        i2c0: &mut B0,
        i2c1: &mut B1,
    ) -> bool {
        let [devices1, devices0] = constants::PCA9544_NUM_DEVICES;
        let (ok0, ok1) = join(
            Self::init_bus(pca, at42, i2c0, devices0),
            Self::init_bus(pca, at42, i2c1, devices1),
        )
        .await;
        ok0 && ok1
    }

    /// バス 1 系統のセンサーを初期化する（num_devices: PCA9544 の台数。0 なら何もしない）
    async fn init_bus<B: I2c>(
        pca: &pca9544::Pca9544,
        at42: &at42qt::At42Qt1070,
        i2c: &mut B,
        num_devices: u8,
    ) -> bool {
        // 失敗したチャネルがあっても、残りのチャネルの初期化は続ける。
        // 一部のチップや配線の不具合で、正常なチップまで初期化されないと、回路の不具合の調査が難しくなるため
        let mut all_ok = true;
        for dev in 0..num_devices {
            for ch in 0..constants::PCA9544_NUM_CHANNELS {
                // タイムアウトだけでなく、I2C のエラー（チップが無いときの NACK など）も失敗とする
                let selected = matches!(
                    with_timeout(
                        Duration::from_millis(Self::INIT_I2C_TIMEOUT_MS),
                        pca.select(i2c, dev, Self::CH_CONVERSION[ch as usize]),
                    )
                    .await,
                    Ok(Ok(()))
                );
                // 切り替えに失敗したチャネルのチップは初期化しない
                let initialized = selected
                    && matches!(
                        with_timeout(
                            Duration::from_millis(Self::INIT_I2C_TIMEOUT_MS),
                            at42.init(i2c),
                        )
                        .await,
                        Ok(Ok(()))
                    );
                all_ok &= initialized;
            }
            // 次の PCA9544 に移る前に切断する（AT42QT1070 のアドレスはすべて同じなので）
            all_ok &= matches!(
                with_timeout(
                    Duration::from_millis(Self::INIT_I2C_TIMEOUT_MS),
                    pca.disconnect(i2c, dev),
                )
                .await,
                Ok(Ok(()))
            );
        }
        all_ok
    }

    /// 2 系統のバスを同時にスキャンし、全キーの生値と読み取り成功フラグを更新する。
    /// 読み取りに失敗したキーはフラグを 0 にし、生値は前回のままにする。
    /// I2C の待ちは割り込みで起きるので、1 つのタスクの中で 2 系統の通信が並んで進む（時間は長いほうの 1 系統分）
    pub async fn touch_sensor_scan<B0: I2c, B1: I2c>(
        &mut self,
        pca: &pca9544::Pca9544,
        at42: &at42qt::At42Qt1070,
        i2c0: &mut B0,
        i2c1: &mut B1,
    ) {
        // キー番号は I2C1 のキーが先、I2C0 のキーが後（doc/hw96_firmware261114.md §5.3）
        let (raw1, raw0) = self.raw_value.split_at_mut(constants::I2C1_KEYS);
        let (valid0, valid1) = join(
            Self::scan_bus(pca, at42, i2c0, raw0, &I2C0_STAT),
            Self::scan_bus(pca, at42, i2c1, raw1, &I2C1_STAT),
        )
        .await;
        self.valid = valid1 | (valid0 << constants::I2C1_KEYS);
    }

    /// バス 1 系統をスキャンし、raw（このバスのキーの範囲）を更新する。
    /// 読み取り成功フラグ（1 bit / キー、ビット 0 がこのバスの最初のキー）を返す。キーが無いバスでは何もしない。
    /// キーの並びは PCA9544 → ch → チップのキーの順。stat はこのバスの診断値
    async fn scan_bus<B: I2c>(
        pca: &pca9544::Pca9544,
        at42: &at42qt::At42Qt1070,
        i2c: &mut B,
        raw: &mut [u16],
        stat: &I2cBusStat,
    ) -> u128 {
        const KEYS_PER_PCA: usize =
            constants::PCA9544_NUM_CHANNELS as usize * constants::AT42QT_KEYS_PER_DEVICE;

        let mut valid = 0u128;
        for (dev, dev_raw) in raw.as_chunks_mut::<KEYS_PER_PCA>().0.iter_mut().enumerate() {
            for (ch, chip_raw) in dev_raw
                .as_chunks_mut::<{ constants::AT42QT_KEYS_PER_DEVICE }>()
                .0
                .iter_mut()
                .enumerate()
            {
                let start = Instant::now();
                let selected = matches!(
                    with_timeout(
                        Duration::from_millis(Self::PCA_TIMEOUT_MS),
                        pca.select(i2c, dev as u8, Self::CH_CONVERSION[ch]),
                    )
                    .await,
                    Ok(Ok(()))
                );
                record_i2c(stat, &stat.select_time, start, selected);
                // 切り替えに失敗したチャネルは読まない（このチップのキーは読み取り失敗になる）
                if !selected {
                    continue;
                }

                let mut raw_data = [0u16; constants::AT42QT_KEYS_PER_DEVICE];
                let start = Instant::now();
                let read_ok = matches!(
                    with_timeout(
                        Duration::from_millis(Self::AT42_READ_TIMEOUT_MS),
                        at42.read_6key(i2c, &mut raw_data),
                    )
                    .await,
                    Ok(Ok(()))
                );
                record_i2c(stat, &stat.read_time, start, read_ok);
                if !read_ok {
                    continue;
                }

                let first_key = dev * KEYS_PER_PCA + ch * constants::AT42QT_KEYS_PER_DEVICE;
                for (key, (slot, &new)) in chip_raw.iter_mut().zip(&raw_data).enumerate() {
                    let old = *slot;
                    let mut value = new;
                    if old != 0 && value.abs_diff(old) >= Self::HI_LO_REREAD_DIFF {
                        // hi/lo ずれの疑い。このキーだけ読み直す。失敗したら前回の値を使う
                        stat.reread_count.fetch_add(1, Ordering::Relaxed);
                        value = match with_timeout(
                            Duration::from_millis(Self::AT42_READ_TIMEOUT_MS),
                            at42.read_1key(i2c, key as u8),
                        )
                        .await
                        {
                            Ok(Ok(value)) => value,
                            _ => {
                                stat.fail_count.fetch_add(1, Ordering::Relaxed);
                                old
                            }
                        };
                    }
                    *slot = value;
                    valid |= 1u128 << (first_key + key);
                }
            }
            // 次の PCA9544 に移る前に切断する（AT42QT1070 のアドレスはすべて同じなので）
            let start = Instant::now();
            let result = with_timeout(
                Duration::from_millis(Self::PCA_TIMEOUT_MS),
                pca.disconnect(i2c, dev as u8),
            )
            .await;
            record_i2c(
                stat,
                &stat.disconnect_time,
                start,
                matches!(result, Ok(Ok(()))),
            );
        }
        valid
    }

    /// 最後のスキャンの生値（hi/lo ずれを読み直した後）と読み取り成功フラグ（1 bit / キー）。
    /// 読み取りに失敗したキーはフラグが 0 で、生値は前回のまま
    pub fn raw(&self) -> (&[u16; constants::TOTAL_QT_KEYS], u128) {
        (&self.raw_value, self.valid)
    }
}
