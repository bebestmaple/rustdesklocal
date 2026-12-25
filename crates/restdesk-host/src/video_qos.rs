//! 视频服务质量（QoS）控制：网络延迟探测、自适应帧率与自适应码率。
//!
//! 算法对照 RustDesk 的 `src/server/video_qos.rs` 裁剪移植：
//! - 被控端每秒发送一次 `TestDelay` 探针，主控端原样回显，被控端用往返耗时衡量
//!   排在视频帧之后的队列延迟；
//! - 根据队列延迟（扣除路径基线 RTT）调整每个观看者的目标帧率，流帧率取所有观看者的最小值；
//! - 根据确认的拥塞调整码率比例 `ratio`，并限制恢复速度与最低比例；
//! - 本项目视频帧是 JPEG，因此把 RustDesk 的“码率比例”映射为 JPEG 质量系数：
//!   `有效质量 = 用户设定质量 × ratio / 当前画质档位目标比例`，比例只会让质量下降，不会超过用户设定值。

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 码率比例常量（与 RustDesk `libs/scrap/src/common/codec.rs` 一致）。
pub const BR_BEST: f32 = 1.5;
pub const BR_BALANCED: f32 = 0.67;
pub const BR_SPEED: f32 = 0.5;

/// 画质档位，对应 RustDesk 的 `Quality`：比例越大，允许的目标码率越高。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Quality {
    Best,
    Balanced,
    Low,
    Custom(f32),
}

impl Default for Quality {
    fn default() -> Self {
        Self::Balanced
    }
}

impl Quality {
    /// 目标码率比例。
    pub fn ratio(&self) -> f32 {
        match self {
            Quality::Best => BR_BEST,
            Quality::Balanced => BR_BALANCED,
            Quality::Low => BR_SPEED,
            Quality::Custom(v) => *v,
        }
    }
}

/// 把用户设定的 JPEG 质量（10..=95）映射到 RustDesk 的三档画质；
/// 三档只决定拥塞时可下调的下限与恢复上限，实际基准质量仍由用户设定值决定。
pub fn quality_from_jpeg_quality(jpeg_quality: u8) -> Quality {
    if jpeg_quality <= 60 {
        Quality::Low
    } else if jpeg_quality <= 82 {
        Quality::Balanced
    } else {
        Quality::Best
    }
}

/*
FPS adjust（与 RustDesk 保持一致的规则概要）:
a. 新观看者加入 => 帧率设为 INIT_FPS；
b. 收到 TestDelay 回包 => 按超过连接基线 RTT 的额外延迟调整帧率：
   启动阶段连续两次额外延迟 < 50ms 可翻倍逼近上限；
   额外延迟 < 150ms 视为良好回包，逐步恢复，降帧后连续两次良好回包可回到降帧前水平；
   额外延迟 >= 150ms 视为拥塞回包，连续三次确认后才降帧，单次最多降五分之一；
   额外延迟 >= 1000ms 直接减半；刚快速恢复又拥塞时 600ms 也可减半。
   在码率仍可下调（ABR）时优先降码率，帧率保留下限；
c. 探针超过 2 秒未回 => 每过一秒按超时秒数继续减半，最低 MIN_AUTO_FPS，
   且不超过探针卡住时的参考帧率；迟到的回包不再重复降帧。
d. 实际推流帧率取所有观看者的最小值。

ratio adjust:
a. 用户设置画质 => 立即把比例更新为该档位的目标比例；
b. 每 3 秒根据网络延迟调整一次比例：延迟良好且画面动态时上调，每次最多增加约 150kbps；
   确认拥塞（连续两次坏回包，或探针在第二个一秒节拍仍超过 2 秒未回）时按延迟严重程度下调；
c. 确认拥塞时立即下调，受 3 秒冷却限制。

delay:
    TestDelay 与视频帧共用同一条 FIFO 连接，测到的是视频帧前面的队列延迟而不是纯路径 RTT。
    基线从首个回包开始、遇到更低延迟立即跟随；旧窗口最小值在 20 个新回包后过期，
    只有近期最低值不再上升时才缓慢学习更高的基线。
*/

// 常量（与 RustDesk video_qos.rs 一致）
pub const FPS: u32 = 30;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 120;
pub const INIT_FPS: u32 = 15;
const MIN_AUTO_FPS: u32 = 5;

// 不同画质档位的码率比例边界
const BR_MAX: f32 = 40.0;
const BR_MIN: f32 = 0.2;
const BR_MIN_HIGH_RESOLUTION: f32 = 0.1;
const MAX_BR_MULTIPLE: f32 = 1.0;

const HISTORY_DELAY_LEN: usize = 2;
const ADJUST_RATIO_INTERVAL: usize = 3;
const DYNAMIC_SCREEN_THRESHOLD: usize = 2;
const DELAY_THRESHOLD_150MS: u32 = 150;
const RESTORE_GUARD_SAMPLES: u8 = 5;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Default, Debug, Clone)]
struct UserDelay {
    stall_ticks: u8,
    delay_history: VecDeque<u32>,
    fps: Option<u32>,
    rtt_calculator: RttCalculator,
    quick_increase_fps_count: usize,
    increase_fps_count: usize,
    consecutive_bad_samples: usize,
    fps_bad_samples: u8,
    good_samples: usize,
    replies_after_bitrate_reduction: Option<u8>,
    fps_before_congestion: Option<u32>,
    samples_since_restore: Option<u8>,
    stall_reference_fps: Option<u32>,
    startup_good_samples: u8,
}

impl UserDelay {
    fn add_delay(&mut self, delay: u32) {
        if self.delay_history.len() >= HISTORY_DELAY_LEN {
            self.delay_history.pop_front();
        }
        self.delay_history.push_back(delay);
    }

    fn limit_fps_change(
        &mut self,
        current_fps: u32,
        fps: u32,
        delay: u32,
        bitrate_first: bool,
        braked: bool,
    ) -> u32 {
        // 单个尖峰会在均值中停留数个样本，拥塞必须由新的回包确认。
        let delay = delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default());
        if let Some(samples) = self.samples_since_restore.as_mut() {
            *samples = samples.saturating_add(1);
        }
        if delay < DELAY_THRESHOLD_150MS {
            self.consecutive_bad_samples = 0;
            self.fps_bad_samples = 0;
            self.replies_after_bitrate_reduction = None;
            self.good_samples = (self.good_samples + 1).min(3);
            return self.recover(current_fps, fps);
        }
        self.consecutive_bad_samples = (self.consecutive_bad_samples + 1).min(3);
        self.fps_bad_samples = (self.fps_bad_samples + 1).min(3);
        if let Some(replies) = self.replies_after_bitrate_reduction.as_mut() {
            *replies = (*replies + 1).min(2);
        }
        let failed_restore = delay >= 600
            && self
                .samples_since_restore
                .is_some_and(|samples| samples <= RESTORE_GUARD_SAMPLES);
        // 刚恢复就拥塞的档位不是可回退的目标。
        if self
            .samples_since_restore
            .is_some_and(|samples| samples <= RESTORE_GUARD_SAMPLES)
            && (failed_restore || self.consecutive_bad_samples >= 3)
        {
            self.fps_before_congestion = Some(current_fps - current_fps / 4);
            self.samples_since_restore = None;
        }
        // 超时刹车已经针对该探针降过帧，迟到回包不再重复处理。
        if fps >= current_fps || braked {
            return current_fps;
        }
        // 额外延迟达到一秒不能再等下一次确认。
        if !failed_restore
            && delay < 1000
            && (self.fps_bad_samples < 3
                || (bitrate_first && self.replies_after_bitrate_reduction.unwrap_or_default() < 2))
        {
            return current_fps;
        }
        let divisor = if delay >= 1000 || failed_restore {
            2
        } else {
            5
        };
        self.on_reduction(current_fps);
        fps.max(current_fps.saturating_sub((current_fps / divisor).max(1)))
    }

    // 新的低延迟回包允许恢复，即使均值里仍有尖峰：先小幅恢复，再回到拥塞前水平。
    fn recover(&mut self, current_fps: u32, fps: u32) -> u32 {
        let gradual = current_fps + (current_fps / 10).max(1);
        let level = self
            .fps_before_congestion
            .filter(|level| *level > current_fps);
        match (self.good_samples, level) {
            (2 | 3, Some(level)) => {
                self.fps_before_congestion = None;
                self.samples_since_restore = Some(0);
                fps.max(level)
            }
            (3, None) => {
                self.fps_before_congestion = None;
                fps.max(current_fps + (current_fps / 5).max(2))
            }
            _ => gradual,
        }
    }

    fn accelerate_startup(
        &mut self,
        current_fps: u32,
        fps: u32,
        cap: u32,
        delay: u32,
        braked: bool,
    ) -> u32 {
        if self.startup_good_samples == u8::MAX {
            return fps;
        }
        let excess = delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default());
        // 低负载样本不能证明容量：每一步要求连续两次干净回包，出现队列增长迹象立即停止启动加速。
        if braked || excess >= 50 || current_fps >= cap {
            self.startup_good_samples = u8::MAX;
            return fps;
        }
        self.startup_good_samples += 1;
        if self.startup_good_samples < 2 {
            return fps;
        }
        self.startup_good_samples = 0;
        let accelerated = fps.max(current_fps.saturating_mul(2)).min(cap);
        if accelerated >= cap {
            self.startup_good_samples = u8::MAX;
        }
        accelerated
    }

    // 一轮拥塞的第一次降帧会记住可恢复的目标档位。
    fn on_reduction(&mut self, current_fps: u32) {
        self.startup_good_samples = u8::MAX;
        self.good_samples = 0;
        self.fps_bad_samples = 0;
        if self.fps_before_congestion.is_none() {
            self.fps_before_congestion = Some(current_fps);
        }
    }

    // 码率只在确认拥塞时下调：连续两次坏回包，或探针在第二个超时秒仍卡住。
    // 单次慢回包或短时卡顿属于抖动，静态画面一旦被下调就再也挣不回来。
    fn needs_bitrate_reduction(&self) -> bool {
        self.consecutive_bad_samples >= 2 || self.stall_ticks >= 2
    }

    // 该观看者自身证据要求的码率下调步长；证据与严重程度都必须来自同一观看者。
    fn ratio_reduction(&self) -> Option<f32> {
        if !self.needs_bitrate_reduction() {
            return None;
        }
        let excess = self.avg_delay();
        let confirmed = self.consecutive_bad_samples >= 3;
        Some(if excess < 200 {
            0.95
        } else if excess < 300 {
            0.9
        } else if excess < 500 {
            if confirmed { 0.7 } else { 0.85 }
        } else if confirmed {
            0.5
        } else {
            0.8
        })
    }

    // 高于基线的平均延迟：队列在路径本身之外额外增加的耗时。
    fn avg_delay(&self) -> u32 {
        if self.delay_history.is_empty() {
            return DELAY_THRESHOLD_150MS;
        }
        let avg_delay = self.delay_history.iter().sum::<u32>() / self.delay_history.len() as u32;
        avg_delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default())
    }
}

#[derive(Default, Debug, Clone)]
struct UserData {
    auto_adjust_fps: Option<u32>,
    custom_fps: Option<u32>,
    quality: Option<(i64, Quality)>,
    delay: UserDelay,
    joined_at: Option<Instant>,
}

impl UserData {
    // 观看者要求的帧率上限（自定义上限与自动降帧上限取更小值）。
    fn fps_cap(&self) -> u32 {
        let mut fps = self.custom_fps.unwrap_or(FPS);
        if let Some(auto_adjust_fps) = self.auto_adjust_fps {
            if fps == 0 || auto_adjust_fps < fps {
                fps = auto_adjust_fps;
            }
        }
        fps.clamp(MIN_FPS, MAX_FPS)
    }
}

#[derive(Default, Debug, Clone)]
struct DisplayData {
    send_counter: usize,
    support_changing_quality: bool,
}

/// 视频 QoS 控制器。
pub struct VideoQoS {
    fps: u32,
    ratio: f32,
    users: HashMap<i32, UserData>,
    displays: HashMap<String, DisplayData>,
    bitrate_store: u32,
    adjust_ratio_instant: Instant,
    abr_config: bool,
    first_reply_adjusts_ratio: bool,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl Default for VideoQoS {
    fn default() -> Self {
        VideoQoS {
            fps: FPS,
            ratio: BR_BALANCED,
            users: Default::default(),
            displays: Default::default(),
            bitrate_store: 0,
            adjust_ratio_instant: Instant::now(),
            abr_config: true,
            // 与 RustDesk 一致：Linux 上首个回包不触发比例调整，其余平台触发。
            first_reply_adjusts_ratio: !cfg!(target_os = "linux"),
            #[cfg(test)]
            test_now: None,
        }
    }
}

impl VideoQoS {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    fn since(&self, instant: Instant) -> Duration {
        self.now().saturating_duration_since(instant)
    }

    #[cfg(test)]
    fn advance_ms(&mut self, ms: u64) {
        self.test_now = Some(self.now() + Duration::from_millis(ms));
    }
}

// 基础功能
impl VideoQoS {
    /// 每帧间隔。
    pub fn spf(&self) -> Duration {
        Duration::from_secs_f32(1. / (self.fps() as f32))
    }

    /// 当前推流帧率（落在合法范围内，非法时回退到 FPS）。
    pub fn fps(&self) -> u32 {
        let fps = self.fps;
        if fps >= MIN_FPS && fps <= MAX_FPS {
            fps
        } else {
            FPS
        }
    }

    /// 记录当前实际码率（kbps），用于限制每次恢复的增量约为 150kbps。
    pub fn store_bitrate(&mut self, bitrate: u32) {
        self.bitrate_store = bitrate;
    }

    /// 最近记录的码率（kbps）。
    pub fn bitrate(&self) -> u32 {
        self.bitrate_store
    }

    /// 当前码率比例（越界时回退到均衡档）。
    pub fn ratio(&mut self) -> f32 {
        if self.ratio < BR_MIN_HIGH_RESOLUTION || self.ratio > BR_MAX {
            self.ratio = BR_BALANCED;
        }
        self.ratio
    }

    /// 是否启用自适应码率（对应 RustDesk 的 `enable-abr` 选项）。
    pub fn set_abr(&mut self, enabled: bool) {
        self.abr_config = enabled;
    }

    /// 自适应码率是否开启。
    pub fn abr(&self) -> bool {
        self.abr_config
    }

    /// 指定显示源是否支持动态修改质量参数（JPEG 编码始终支持）。
    pub fn set_support_changing_quality(&mut self, video_service_name: &str, support: bool) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.support_changing_quality = support;
        }
    }

    /// 是否处于可变码率状态。
    pub fn in_vbr_state(&self) -> bool {
        self.abr_config && self.displays.iter().all(|e| e.1.support_changing_quality)
    }

    /// 把当前码率比例映射为实际 JPEG 质量：以用户设定质量为基准按比例缩放，且不超过设定值。
    pub fn jpeg_quality(&self, base_quality: u8) -> u8 {
        let target = self.latest_quality().ratio().max(BR_MIN_HIGH_RESOLUTION);
        let factor = (self.ratio / target).clamp(0.0, 1.0);
        (f32::from(base_quality) * factor).round().clamp(10.0, 95.0) as u8
    }
}

// 观看者会话管理
impl VideoQoS {
    /// 初始化新观看者会话。
    pub fn on_connection_open(&mut self, id: i32) {
        let user = UserData {
            joined_at: Some(self.now()),
            ..Default::default()
        };
        self.users.insert(id, user);
    }

    /// 清理观看者会话。
    pub fn on_connection_close(&mut self, id: i32) {
        self.users.remove(&id);
        if self.users.is_empty() {
            *self = Default::default();
            return;
        }
        // 推流立即跟随剩余观看者；离开观看者的启动保护随条目一起移除。
        self.adjust_fps();
    }

    /// 设置观看者请求的帧率上限（对应 RustDesk 的 `custom_fps`）。
    pub fn user_custom_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.custom_fps = Some(fps);
        }
    }

    /// 设置客户端自动降帧后的帧率上限（对应 RustDesk 的 `AutoAdjustFps`）。
    #[allow(dead_code)]
    pub fn user_auto_adjust_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.auto_adjust_fps = Some(fps);
        }
    }

    /// 设置观看者画质档位（对应 RustDesk 的 `image_quality`），并立即更新比例。
    pub fn user_image_quality(&mut self, id: i32, quality: Quality) {
        let quality = Some((now_ms(), quality));
        if let Some(user) = self.users.get_mut(&id) {
            user.quality = quality;
            self.ratio = self.latest_quality().ratio();
        }
    }

    /// 设置观看者 JPEG 质量（10..=95），按三档画质映射为自适应比例基准。
    pub fn user_custom_quality(&mut self, id: i32, jpeg_quality: u8) {
        self.user_image_quality(id, quality_from_jpeg_quality(jpeg_quality));
    }

    /// 收到 TestDelay 回包：按测得的队列往返延迟调整帧率与比例。
    pub fn user_network_delay(&mut self, id: i32, delay: u32) {
        let target_ratio = self.latest_quality().ratio();
        // 对按固定码率编码的编码器，少发帧并不会少占带宽，必须先降码率；
        // JPEG 编码的帧大小随质量变化，但这里仍沿用同一优先级以保持行为一致。
        let bitrate_first = self.can_reduce_bitrate();

        // 网络较差时，较低的帧率可以让反应更快并保持画质。
        let (min_fps, normal_fps) = if target_ratio >= BR_BEST {
            (8, 16)
        } else if target_ratio >= BR_BALANCED {
            (10, 20)
        } else {
            (12, 24)
        };

        let dividend_ms = DELAY_THRESHOLD_150MS * min_fps;

        let mut adjust_ratio = false;
        let mut reduce_bitrate = false;
        if let Some(user) = self.users.get_mut(&id) {
            let delay = delay.max(10);
            // 无论回包是否由超时刹车触发，都关闭当前未决探针。
            user.delay.stall_ticks = 0;
            let braked = user.delay.stall_reference_fps.take().is_some();
            let old_avg_delay = user.delay.avg_delay();
            if !braked {
                user.delay.rtt_calculator.update(delay);
            }
            user.delay.add_delay(delay);
            let mut avg_delay = user.delay.avg_delay();
            avg_delay = avg_delay.max(10);
            let user_cap = user.fps_cap();
            let current_fps = user.delay.fps.unwrap_or(INIT_FPS.min(user_cap));
            let mut fps = current_fps;

            // 基于网络延迟的自适应帧率调整。
            if avg_delay < 50 {
                user.delay.quick_increase_fps_count += 1;
                let mut step = if fps < normal_fps { 1 } else { 0 };
                if user.delay.quick_increase_fps_count >= 3 {
                    // 连续三次良好样本后更积极地加帧。
                    user.delay.quick_increase_fps_count = 0;
                    step = 5;
                }
                fps = min_fps.max(fps + step);
            } else if avg_delay < 100 {
                let step = if avg_delay < old_avg_delay {
                    if fps < normal_fps { 1 } else { 0 }
                } else {
                    0
                };
                fps = min_fps.max(fps + step);
            } else if avg_delay < DELAY_THRESHOLD_150MS {
                fps = min_fps.max(fps);
            } else {
                let devide_fps = ((fps as f32) / (avg_delay as f32 / DELAY_THRESHOLD_150MS as f32))
                    .ceil() as u32;
                if avg_delay < 200 {
                    fps = min_fps.max(devide_fps);
                } else if avg_delay < 300 {
                    fps = min_fps.min(devide_fps);
                } else if avg_delay < 600 {
                    fps = dividend_ms / avg_delay;
                } else {
                    fps = (dividend_ms / avg_delay).min(devide_fps);
                }
            }

            if avg_delay < DELAY_THRESHOLD_150MS {
                user.delay.increase_fps_count += 1;
            } else {
                user.delay.increase_fps_count = 0;
            }
            if user.delay.increase_fps_count >= 3 {
                // 连续三次稳定样本后尝试小幅加帧。
                user.delay.increase_fps_count = 0;
                fps += 1;
            }

            if avg_delay > 50 {
                user.delay.quick_increase_fps_count = 0;
            }

            if bitrate_first {
                // 码率还能继续下调时，帧率保留下限。
                fps = fps.max(min_fps);
            }
            fps = fps.max(MIN_AUTO_FPS.min(user_cap));
            fps = user
                .delay
                .limit_fps_change(current_fps, fps, delay, bitrate_first, braked);
            fps = user
                .delay
                .accelerate_startup(current_fps, fps, user_cap, delay, braked);
            reduce_bitrate = bitrate_first
                && user.delay.needs_bitrate_reduction()
                && user.delay.replies_after_bitrate_reduction.is_none();
            fps = fps.clamp(MIN_FPS, user_cap);
            // 首个网络延迟回包。
            adjust_ratio = user.delay.fps.is_none();
            user.delay.fps = Some(fps);
            let base = user.delay.rtt_calculator.get_rtt().unwrap_or_default();
            log::trace!(
                "qos_trace t={} id={id} delay={delay} base={base} excess={} avg={avg_delay} bad={} good={} braked={braked} fps={fps} ratio={:.3} reduce_bitrate={reduce_bitrate}",
                now_ms(),
                delay.saturating_sub(base),
                user.delay.consecutive_bad_samples,
                user.delay.good_samples,
                self.ratio,
            );
        }
        self.adjust_fps();
        // 观看者的首次回包也作为一次周期调整的触发点，但同样受冷却限制。
        if adjust_ratio
            && self.first_reply_adjusts_ratio
            && self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64
        {
            self.adjust_ratio(false);
        }
        if reduce_bitrate
            && self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64
        {
            self.adjust_ratio(false);
        }
    }

    /// 探针超时检查：由每秒节拍调用，`elapsed` 为未决探针已经等待的毫秒数。
    pub fn user_delay_response_elapsed(&mut self, id: i32, elapsed: u128) {
        let Some(user) = self.users.get_mut(&id) else {
            return;
        };
        if elapsed <= 2000 {
            return;
        }
        user.delay.stall_ticks = user.delay.stall_ticks.saturating_add(1);
        user.delay.add_delay(elapsed as u32);
        // 探针超过两秒后每多等一秒再减半一次：2 秒减半、3 秒四分之一，直到下限。
        let reference = match user.delay.stall_reference_fps {
            Some(reference) => reference,
            None => {
                let reference = user.delay.fps.unwrap_or(INIT_FPS.min(user.fps_cap()));
                user.delay.stall_reference_fps = Some(reference);
                user.delay.on_reduction(reference);
                reference
            }
        };
        let divisor = 1u32 << ((elapsed / 1000) as u32).saturating_sub(1).min(5);
        let user_cap = user.fps_cap();
        // 下限只是下限，不是抬升：已经低于下限的目标保持不变。
        let current = user.delay.fps.unwrap_or(reference);
        let fps = (reference / divisor)
            .clamp(MIN_AUTO_FPS.min(user_cap), user_cap)
            .min(current);
        user.delay.fps = Some(fps);
        log::trace!(
            "qos_trace t={} id={id} timeout={elapsed} fps={fps}",
            now_ms()
        );
        self.adjust_fps();
    }
}

// 公共调整函数
impl VideoQoS {
    /// 注册一个显示源。
    pub fn new_display(&mut self, video_service_name: String) {
        self.displays
            .insert(video_service_name, DisplayData::default());
    }

    /// 移除显示源。
    pub fn remove_display(&mut self, video_service_name: &str) {
        self.displays.remove(video_service_name);
    }

    /// 每个统计周期调用：累加周期内编码帧数，并驱动比例调整或帧率调整。
    pub fn update_display_data(&mut self, video_service_name: &str, send_counter: usize) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.send_counter += send_counter;
        }
        self.adjust_fps();
        let abr_enabled = self.in_vbr_state();
        if abr_enabled {
            if self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64 {
                let dynamic_screen = self
                    .displays
                    .iter()
                    .any(|d| d.1.send_counter >= ADJUST_RATIO_INTERVAL * DYNAMIC_SCREEN_THRESHOLD);
                self.adjust_ratio(dynamic_screen);
            }
        } else {
            self.ratio = self.latest_quality().ratio();
        }
    }

    #[inline]
    fn highest_fps(&self) -> u32 {
        self.users
            .values()
            .map(|u| u.fps_cap())
            .min()
            .unwrap_or(FPS)
            .clamp(MIN_FPS, MAX_FPS)
    }

    /// 所有观看者中最新的画质档位。
    pub fn latest_quality(&self) -> Quality {
        self.users
            .iter()
            .map(|(_, u)| u.quality)
            .filter(|q| *q != None)
            .max_by(|a, b| a.unwrap_or_default().0.cmp(&b.unwrap_or_default().0))
            .flatten()
            .unwrap_or((0, Quality::Balanced))
            .1
    }

    // 当前画质允许的最低比例：高分辨率下仍保留约 1Mbps。
    fn min_ratio(&self) -> f32 {
        let current_bitrate = self.bitrate();
        let ratio_1mbps = if current_bitrate > 0 {
            Some((self.ratio * 1000.0 / current_bitrate as f32).max(BR_MIN_HIGH_RESOLUTION))
        } else {
            None
        };
        match self.latest_quality() {
            Quality::Best => {
                let mut min = BR_BEST / 2.5;
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN)
            }
            Quality::Balanced => {
                let mut min = (BR_BALANCED / 2.0).min(0.4);
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN_HIGH_RESOLUTION)
            }
            Quality::Low | Quality::Custom(_) => BR_MIN_HIGH_RESOLUTION,
        }
    }

    // 是否还能继续用下调码率来应对拥塞；离下限不到 2% 时再降没有意义。
    fn can_reduce_bitrate(&self) -> bool {
        self.in_vbr_state() && !self.displays.is_empty() && self.ratio > self.min_ratio() * 1.02
    }

    // 每次比例调整都开启新的动态画面上报窗口。
    fn reset_send_counters(&mut self) {
        self.displays.values_mut().for_each(|d| d.send_counter = 0);
    }

    // 根据网络延迟与画面动态程度调整码率比例。
    fn adjust_ratio(&mut self, dynamic_screen: bool) {
        if !self.in_vbr_state() {
            return;
        }
        let max_delay = self.users.iter().map(|u| u.1.delay.avg_delay()).max();
        let Some(max_delay) = max_delay else {
            return;
        };
        // 每个观看者按自身延迟判断，推流取所有观看者中最保守的下调步长。
        let reduction = self
            .users
            .values()
            .filter_map(|u| u.delay.ratio_reduction())
            .reduce(f32::min);
        if reduction.is_none() && max_delay >= DELAY_THRESHOLD_150MS {
            // 延迟偏高但尚未确认：不调整也不进入冷却，下一次回包确认后可立即生效。
            self.reset_send_counters();
            return;
        }

        let target_ratio = self.latest_quality().ratio();
        let current_ratio = self.ratio;
        let current_bitrate = self.bitrate();

        // 每次恢复最多增加约 150kbps 对应的比例。
        let ratio_add_150kbps = if current_bitrate > 0 {
            Some((current_bitrate + 150) as f32 * current_ratio / current_bitrate as f32)
        } else {
            None
        };

        let min = self.min_ratio();
        let max = target_ratio * MAX_BR_MULTIPLE;

        let mut v = current_ratio;

        if let Some(factor) = reduction {
            v = current_ratio * factor;
        } else if max_delay < 50 {
            if dynamic_screen {
                v = current_ratio * 1.15;
            }
        } else if max_delay < 100 {
            if dynamic_screen {
                v = current_ratio * 1.1;
            }
        } else if dynamic_screen {
            v = current_ratio * 1.05;
        }

        // 限制恢复速率，保持稳定。
        if let Some(ratio_add_150kbps) = ratio_add_150kbps {
            if v > ratio_add_150kbps
                && ratio_add_150kbps > current_ratio
                && current_ratio >= BR_SPEED
            {
                v = ratio_add_150kbps;
            }
        }

        if reduction.is_some() {
            for user in self.users.values_mut() {
                if user.delay.needs_bitrate_reduction()
                    && user.delay.replies_after_bitrate_reduction.is_none()
                {
                    // 可能有一个未决探针在码率调整前已经发出。
                    user.delay.replies_after_bitrate_reduction =
                        Some(if v.clamp(min, max) < current_ratio {
                            0
                        } else {
                            2
                        });
                }
            }
        }
        self.ratio = v.clamp(min, max);
        self.reset_send_counters();
        self.adjust_ratio_instant = self.now();
    }

    // 根据网络延迟与观看者画质设置调整推流帧率。
    fn adjust_fps(&mut self) {
        let highest_fps = self.highest_fps();
        let mut fps = self
            .users
            .iter()
            .map(|u| u.1.delay.fps.unwrap_or(INIT_FPS))
            .min()
            .unwrap_or(INIT_FPS);

        // 观看者加入后的第一秒内保持 INIT_FPS，保证建立连接时稳定。
        if self.users.values().any(|u| {
            u.joined_at
                .is_some_and(|joined| self.since(joined).as_secs() < 1)
        }) {
            fps = fps.min(INIT_FPS);
        }

        self.fps = fps.clamp(MIN_FPS, highest_fps);
    }
}

#[derive(Default, Debug, Clone)]
struct RttCalculator {
    baseline: Option<u32>,
    samples: VecDeque<u32>,
}

impl RttCalculator {
    const WINDOW_SAMPLES: usize = 20;
    const MAX_INCREASE_MS: u32 = 50;

    pub fn update(&mut self, delay: u32) {
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(delay);
        let baseline = self.baseline.unwrap_or(delay).min(delay);
        self.baseline = Some(baseline);

        if self.samples.len() < Self::WINDOW_SAMPLES {
            return;
        }
        let half = Self::WINDOW_SAMPLES / 2;
        let older_min = self.samples.iter().take(half).min().copied();
        let recent_min = self.samples.iter().skip(half).min().copied();
        let (Some(older_min), Some(recent_min)) = (older_min, recent_min) else {
            return;
        };
        // 最低值持续上升可能是队列增长；允许 10ms 探针粒度，但等它稳定后再忘记旧基线。
        if recent_min > older_min.saturating_add(10) {
            return;
        }
        let rise = older_min.min(recent_min).saturating_sub(baseline);
        if rise > 0 {
            self.baseline = Some(baseline + (rise / 2).clamp(1, Self::MAX_INCREASE_MS));
        }
    }

    pub fn get_rtt(&self) -> Option<u32> {
        self.baseline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stable_qos() -> VideoQoS {
        let mut qos = VideoQoS::default();
        qos.advance_ms(2000);
        qos.users.insert(1, UserData::default());
        for _ in 0..12 {
            qos.user_network_delay(1, 10);
        }
        assert_eq!(qos.fps(), FPS);
        qos
    }

    #[test]
    fn occasional_spikes_do_not_accumulate_congestion() {
        let mut qos = stable_qos();
        for delay in [800, 10, 10].repeat(20) {
            qos.user_network_delay(1, delay);
            assert_eq!(qos.fps(), FPS);
        }
    }

    #[test]
    fn delay_history_keeps_two_samples() {
        let mut delay = UserDelay::default();
        for sample in [1, 2, 3] {
            delay.add_delay(sample);
        }
        assert_eq!(delay.delay_history.len(), HISTORY_DELAY_LEN);
    }

    #[test]
    fn response_timeout_recovers_in_two_good_replies() {
        let mut qos = stable_qos();
        qos.user_delay_response_elapsed(1, 3000);
        assert_eq!(qos.fps(), 7);
        qos.user_network_delay(1, 3200);
        assert_eq!(qos.fps(), 7, "迟到回包属于已经被超时刹车的探针");
        qos.user_delay_response_elapsed(1, 0);
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), 8, "一次良好回包不能直接恢复到满帧");
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "第二次良好回包恢复到满帧");
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "第三次保持恢复后的帧率");
    }

    #[test]
    fn restore_aims_lower_after_a_restore_that_congested() {
        let mut qos = stable_qos();
        for _ in 0..2 {
            qos.user_network_delay(1, 1200);
        }
        assert_eq!(qos.fps(), 8);
        qos.user_network_delay(1, 10);
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS);
        // 刚恢复就再次拥塞，下一次恢复目标应更低。
        for _ in 0..3 {
            qos.user_network_delay(1, 400);
        }
        assert!(qos.fps() < FPS);
        qos.user_network_delay(1, 10);
        qos.user_network_delay(1, 10);
        assert!(qos.fps() < FPS, "不能回到刚刚失败的档位：{}", qos.fps());
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "普通恢复最终仍能回到上限");
    }

    #[test]
    fn jpeg_quality_scales_down_with_ratio_and_never_exceeds_base() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);
        qos.new_display("main".to_owned());
        qos.set_support_changing_quality("main", true);
        qos.user_custom_quality(1, 80);
        assert_eq!(qos.jpeg_quality(80), 80, "初始比例等于目标比例");
        // 人为把比例降到目标的一半，质量应随之下降且不超过基准值。
        qos.ratio = BR_BALANCED / 2.0;
        let degraded = qos.jpeg_quality(80);
        assert!(degraded < 80 && degraded >= 10, "degraded={degraded}");
        qos.ratio = BR_BEST;
        assert_eq!(qos.jpeg_quality(80), 80, "比例高于目标时不允许超过基准质量");
    }

    mod adaptation;
    mod baseline;
    mod jitter;
    mod recovery;
    mod smoke;
    mod startup;
}
