use embassy_rp::i2c::{self, I2c};
use embassy_rp::peripherals::{I2C0, I2C1};
use embassy_time::{Duration, Instant, Ticker, with_timeout};
use portable_atomic::Ordering;

use crate::constants::*;
use crate::devices;
use crate::error;
use crate::shared::{
    ANALYSIS_TIME, ANY_TOUCH, DEBUG_VALUE, PERIOD_OVERRUN, POINT0, POINT1, POINT2, POINT3, POINT4,
    POINT5, SCAN_TIME, SETTING_MODE, TOUCH_CALIBRATING, TOUCH_EXPRESSION, TOUCH0, TOUCH1, TOUCH2,
    TOUCH3, scan_period_us,
};
use crate::tasks::midi::queue_midi;
use crate::touch;
use touch_algo::playinfo::STATUS_NOTE_MOVED;

//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
//      Touch Task (Core1): I2C0・I2C1 を専有し、スキャン → 信号処理（touch_algo）→ 解析 →
//      ノートイベントの生成を scan_period_us() 毎に行う。ノートイベントは MIDI 送信キューに入れる
//+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++
#[embassy_executor::task]
pub async fn touch_task(
    mut i2c0: I2c<'static, I2C0, i2c::Async>,
    mut i2c1: I2c<'static, I2C1, i2c::Async>,
) {
    use touch_algo::electrode::{ElectrodeSignal, ElectrodeState, Params, State};
    use touch_algo::playinfo::PlayInfo;
    use touch_algo::touch::TouchTracker;

    // 初期化は失敗しても全チャネルを続けるので、すべての I2C がタイムアウト（3ms）しても終わる時間にする。
    // 2 系統を同時に初期化するので 1 系統分: 8ch ×（切替＋初期化）＋ 2 台の切断 = 約 54ms
    const TOUCH_INIT_TIMEOUT_MS: u64 = 150;

    // AT42QT1070 と PCA9544 の生成
    let pca = devices::pca9544::Pca9544::new();
    let at42 = devices::at42qt::At42Qt1070::new();

    // --- init phase ---
    let mut read_touch = touch::read_touch::ReadTouch::new(); // タッチイベントの状態を保持する構造体を生成
    let touch_init_result = with_timeout(
        Duration::from_millis(TOUCH_INIT_TIMEOUT_MS),
        touch::read_touch::ReadTouch::init_touch_sensors(&pca, &at42, &mut i2c0, &mut i2c1),
    )
    .await;
    if !matches!(touch_init_result, Ok(true)) {
        error::set(error::TOUCH_INIT_TIMEOUT);
    }

    // タッチの解析は 2 つの層: depth・position（TouchTracker）→ 演奏情報（PlayInfo）。doc/touch_analysis.md §5
    let mut tracker = TouchTracker::new([0u16; TOTAL_QT_KEYS], TOUCH_RING);
    // debug_stream では作り直すことがあるので、コールバックは名前のある関数にする
    let mut play = PlayInfo::new(on_play_event as PlayCallback);

    // スキャン周期。debug_stream では PC のコマンドで変わるので、毎周期確かめる
    let mut period_us = scan_period_us();
    let mut period = Duration::from_micros(period_us as u64);
    let mut ticker = Ticker::every(period);
    let mut frame = 0u32;
    // 信号処理（ノイズ除去・基準値。doc/touch_baseline.md §3）。タスクの future は静的に確保されるので、
    // 96 キー分（数 KB）でもスタックは使わない
    let mut signal =
        ElectrodeSignal::new([ElectrodeState::INITIAL; TOTAL_QT_KEYS], Params::DEFAULT);
    // 起動直後はチップが自身を校正しているので、この時刻までは信号処理にも解析にも渡さない
    let analysis_start_at = Instant::now() + Duration::from_millis(TOUCH_STARTUP_SETTLE_MS);
    // 次に信号処理と解析を行う時刻。フレームの数ではなく時刻で決める（2026-11-13）。
    // スキャンが周期を超えると ticker.reset() でフレームの間隔が延びるので、フレームの数で決めると解析の間隔も延びる
    // （etude の 2ms 周期では、スキャンに約 2.4ms かかってフレームが約 4.7ms 毎になり、5 フレーム毎の解析が約 23.5ms 毎になっていた）
    let analysis_period = Duration::from_micros(ANALYSIS_PERIOD_US as u64);
    let analysis_tolerance = Duration::from_micros(ANALYSIS_TOLERANCE_US as u64);
    // None は、まだ解析していない（最初の解析のフレームから数え始める）
    let mut next_analysis_at: Option<Instant> = None;
    // debug_stream: 前のフレームで PC にフレームを送っていたか。送り始めたフレームで解析をやり直すため
    #[cfg(feature = "debug_stream")]
    let mut was_streaming = false;

    // Task Loop
    loop {
        ticker.next().await;
        let cycle_start = Instant::now();
        if scan_period_us() != period_us {
            // 周期が変わったら Ticker を作り直す
            period_us = scan_period_us();
            period = Duration::from_micros(period_us as u64);
            ticker = Ticker::every(period);
        }

        // debug_stream: PC がフレームの送信を始めた（start）フレームから、信号処理と解析を起動直後の状態に戻す
        // （基準値の初期取得・noise_floor の計測からやり直す）。PC の解析（replay_algo）は記録の最初のフレームから
        // 校正を始めるので、ファームの EVENT と比べられるようになる（doc/debug_env.md §5.2・doc/touch_analysis.md §8）。
        // DEBUG_STREAMING はこのフレームで 1 回だけ読み、PC に送るかどうかにも同じ値を使う。
        // 送る最初のフレームと、やり直した最初の解析のフレームを必ず同じにするため。
        // チップ自身の校正（起動から TOUCH_STARTUP_SETTLE_MS）は済んでいるので待たない。
        // 作り直すときの一時の値は、12 キーで約 1KB、96 キーで約 8KB（ElectrodeState が約 80 バイト）。
        // 96 キーで debug_stream を使うときは、Core1 のスタック（CORE1_STACK_SIZE）に気を付ける
        #[cfg(feature = "debug_stream")]
        let streaming = {
            let streaming = crate::shared::DEBUG_STREAMING.load(Ordering::Relaxed);
            if streaming && !was_streaming {
                // 鳴っているノートは Note Off が出なくなるので、先に All Notes Off を送る
                queue_midi([0x0b, 0xb0 | MIDI_CH_VIOLIN, 123, 0]);
                signal =
                    ElectrodeSignal::new([ElectrodeState::INITIAL; TOTAL_QT_KEYS], Params::DEFAULT);
                tracker = TouchTracker::new([0u16; TOTAL_QT_KEYS], TOUCH_RING);
                play = PlayInfo::new(on_play_event as PlayCallback);
                next_analysis_at = None;
                TOUCH_CALIBRATING.store(true, Ordering::Relaxed);
            }
            was_streaming = streaming;
            streaming
        };

        // タッチセンサのスキャン
        read_touch
            .touch_sensor_scan(&pca, &at42, &mut i2c0, &mut i2c1)
            .await;
        SCAN_TIME.record(cycle_start.elapsed().as_micros() as u32);

        // デバッグ用: 生値を PC への送信キューに入れる（PC が start を送った後だけ）
        #[cfg(feature = "debug_stream")]
        queue_debug_frame(&read_touch, frame, cycle_start, streaming);

        // 信号処理と解析: TouchTracker・PlayInfo と touch_algo のパラメータは 10ms 毎（8〜10ms）に呼ばれる前提なので、
        // 前の解析から ANALYSIS_PERIOD_US（10ms）経ったフレームで行う。ANALYSIS_TOLERANCE_US まで早くてもよい
        // （2ms 周期のフレームの揺れを吸収する）。遅れたときは、間隔を保つよう次の時刻を ANALYSIS_PERIOD_US 先にし、
        // 1 周期以上遅れたら今のフレームから数え直す（20ms 周期では毎フレーム）。qubit_etude の間引きと同じ決め方。
        // 起動直後の TOUCH_STARTUP_SETTLE_MS の間は行わず、その後の最初の解析のフレームから数え始める
        let analysis_due = match next_analysis_at {
            None => cycle_start >= analysis_start_at,
            Some(at) => cycle_start + analysis_tolerance >= at,
        };
        if analysis_due {
            next_analysis_at = Some(match next_analysis_at {
                Some(at) if cycle_start <= at + analysis_period => at + analysis_period,
                _ => cycle_start + analysis_period,
            });
            let analysis_start = Instant::now();
            // 設定画面にいる間は校正（基準値の速い追従と noise_floor の計測）
            let (raw, valid) = read_touch.raw();
            signal.process(
                cycle_start.as_micros() as u32,
                raw,
                valid,
                SETTING_MODE.load(Ordering::Relaxed),
            );
            // 起動時の校正（初期取得・noise_floor の自動計測）が終わったら、OLED の表示を消す
            if matches!(signal.state(), State::Running | State::Calibrating) {
                TOUCH_CALIBRATING.store(false, Ordering::Relaxed);
            }
            let keys = signal.keys();
            for (ch, key) in keys.iter().enumerate() {
                tracker.set_value(ch, key.output());
            }
            // OLED の表示用: キー 0〜5 の output
            for (point, key) in [&POINT0, &POINT1, &POINT2, &POINT3, &POINT4, &POINT5]
                .into_iter()
                .zip(keys)
            {
                point.store(key.output(), Ordering::Relaxed);
            }
            tracker.update(cycle_start.as_micros() as u32);
            play.update(&tracker);
            publish_touch_state(&tracker, &play);

            tracker.lighten_leds(|_location, _intensity| {
                // LEDの明るさをタッチの強さに応じて変化させる
                //WHITE_LEVEL.store(intensity as u8, Ordering::Relaxed);
            });
            ANALYSIS_TIME.record(analysis_start.elapsed().as_micros() as u32);
        }
        frame = frame.wrapping_add(1);

        // 周期を超えたときは、遅れた周期を取り戻さずに捨てる。
        // Ticker は期限を過ぎていると待たずに連続して完了するため、そのままだと
        // タッチの解析がほぼ 0ms 間隔で呼ばれ、時間の計算が狂う
        if cycle_start.elapsed() > period {
            PERIOD_OVERRUN.fetch_add(1, Ordering::Relaxed);
            ticker.reset();
        }
    }
}

type PlayCallback = fn(u8, u8, u8, f32);

/// PlayInfo の MIDI コールバック: タッチイベントを MIDI パケットに変換して送信キューに入れる
fn on_play_event(status: u8, note: u8, velocity: u8, _location: f32) {
    let status = status & 0xf0; // コマンド部分
    // デバッグ用: PC に Note のイベントを送る
    #[cfg(feature = "debug_stream")]
    queue_note_event(status, note, velocity, _location);
    // 動作モードは無い（2026-11-13）。ノートは MIDI_CH_VIOLIN で送る
    let status = if status == STATUS_NOTE_MOVED {
        0x80 | MIDI_CH_VIOLIN // 移動イベントはNote Offとして扱う
    } else {
        status | MIDI_CH_VIOLIN
    };
    queue_midi([status >> 4, status, note, velocity]);
}

/// 解析の結果を共有状態に書く: タッチ位置 ×100（未タッチは 10000）→ ringled_task・OLED、
/// 指毎の Expression（発音中でなければ 0）→ ringled_task、触れているか → pressure_task、Vibrato Speed（Hz ×10。ビブラートでなければ 0）→ OLED（page 1。
/// doc/touch_analysis.md §4.4）
fn publish_touch_state<F, P>(
    tracker: &touch_algo::touch::TouchTracker<P>,
    play: &touch_algo::playinfo::PlayInfo<F>,
) where
    F: Fn(u8, u8, u8, f32),
    P: AsRef<[u16]> + AsMut<[u16]>,
{
    for (id, slot) in [&TOUCH0, &TOUCH1, &TOUCH2, &TOUCH3].into_iter().enumerate() {
        if let Some(tp) = tracker.touch_point(id) {
            // 触れていないときの位置は 100.0 なので 10000 になる
            slot.store((tp.get_location() * 100.0) as i32, Ordering::Relaxed);
        }
    }
    for (id, slot) in TOUCH_EXPRESSION.iter().enumerate() {
        let value = play.finger_expression(id).unwrap_or(0);
        slot.store(value as u32, Ordering::Relaxed);
    }
    ANY_TOUCH.store(tracker.is_any_touched(), Ordering::Relaxed);
    let vibrato = play.vibrato_hz().map_or(0, |hz| (hz * 10.0 + 0.5) as u32);
    DEBUG_VALUE.store(vibrato, Ordering::Relaxed);
}

/// 最後のスキャンの生値を DEBUG_FRAMES に入れる（待たない）。あふれたら捨てて数える。
/// streaming は、このフレームで読んだ DEBUG_STREAMING（PC が start を送った後か）
#[cfg(feature = "debug_stream")]
fn queue_debug_frame(
    read_touch: &touch::read_touch::ReadTouch,
    seq: u32,
    scan_start: Instant,
    streaming: bool,
) {
    use crate::shared::{DEBUG_DROPPED, DEBUG_FRAMES, DebugFrame};

    if !streaming {
        return;
    }
    let (raw, valid) = read_touch.raw();
    let debug_frame = DebugFrame {
        seq,
        time_us: scan_start.as_micros() as u32,
        valid,
        raw: *raw,
    };
    if DEBUG_FRAMES.try_send(debug_frame).is_err() {
        DEBUG_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Note On/Off/Moved を DEBUG_EVENTS に入れる（PC がポートを開いている間だけ。待たない）
/// status は STATUS_NOTE_ON / OFF / MOVED、location はキー位置
#[cfg(feature = "debug_stream")]
fn queue_note_event(status: u8, note: u8, velocity: u8, location: f32) {
    use crate::tasks::debug_stream::{
        EVENT_NOTE_MOVED, EVENT_NOTE_OFF, EVENT_NOTE_ON, queue_event,
    };
    use touch_algo::playinfo::{STATUS_NOTE_OFF, STATUS_NOTE_ON};

    let kind = match status {
        STATUS_NOTE_ON => EVENT_NOTE_ON,
        STATUS_NOTE_OFF => EVENT_NOTE_OFF,
        STATUS_NOTE_MOVED => EVENT_NOTE_MOVED,
        _ => return,
    };
    let location = (location * 100.0) as u16; // TOUCH0-3 と同じ ×100 の単位
    let [lo, hi] = location.to_le_bytes();
    queue_event(kind, [note, velocity, lo, hi]);
}
