//! 跨语言数据结构：执行边界所需的字段。
//!
//! 所有字段必填（无 serde default）：缺字段即反序列化失败。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Long,
    Short,
}

impl Side {
    pub fn as_dir(self) -> f64 {
        match self {
            Side::Long => 1.0,
            Side::Short => -1.0,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Side::Long => "long",
            Side::Short => "short",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticker {
    pub symbol: String,
    pub last: f64,
}

/// 真实成交聚合出的 1 秒价格点；ts_ms 必须落在整秒边界。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceSample {
    pub ts_ms: i64,
    pub price: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub symbol: String,
    pub side: Side,
    /// 基础币数量（= 张数 × ctVal，与对账层一致）。
    pub size: f64,
    pub entry_price: f64,
    /// 开仓时刻（毫秒）。<=0 表示未知。
    pub opened_ms: i64,
    /// 实际开仓杠杆（交易所持仓的 lever 字段）。0 = 未知，依赖它的规则 fail closed。
    #[serde(default)]
    pub leverage: f64,
}

/// 策略归属持仓（slice 账本）。
///
/// 与净仓解耦：净仓只用于风控/强平/对账，策略自己的入离场只看本 slice。
/// 唯一写入点：实盘 Python（按 clOrdId 前缀归属成交）、回测撮合器（按 order.reason 前缀）。
/// 数量不变量：`Σ(realized_qty + qty) ≤ 该策略累计成交数量`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StrategyPosition {
    /// 策略标识：btp1 / btp2 / band。
    pub strategy: String,
    pub symbol: String,
    pub side: Side,
    /// 当前归属持仓数量（基础币）；平仓时递减，归零即从账本移除。
    pub qty: f64,
    /// 归属均价：只由本策略成交写入，绝不用净仓均价。
    pub entry: f64,
    /// 第一笔归属成交时刻（毫秒）。
    pub opened_ms: i64,
    /// 已生效止损（策略算 → 总阀门只能收紧）。
    #[serde(default)]
    pub stop: Option<f64>,
    /// 已生效止盈。
    #[serde(default)]
    pub target: Option<f64>,
    /// 本 slice 已平数量（已实现，不再参与离场数量计算）。
    #[serde(default)]
    pub realized_qty: f64,
    /// 0=初始 1=保本 2=锁盈 3=跟踪。
    #[serde(default)]
    pub stage: u8,
    /// 历史最大浮盈（R 倍数）。
    #[serde(default)]
    pub peak_r: f64,
    /// 进入“盈利 + 久持”判定的起点（毫秒）；0 = 尚未满足。
    #[serde(default)]
    pub guard_hold_ms: i64,
}

/// 策略信号（解耦层）。
/// 策略（BTP1 / BTP2 / 重力节点 / 阻力带）只输出 Signal，不含仓位/杠杆。
/// OrderIntent 由 SignalAggregator（合并冲突）+ PositionSizer（算仓位）生成。
///
/// 设计原则：
/// - 单币种、单方向、一个 Signal = "在这个位置建议做一笔"
/// - 置信度 0.0~1.0，Aggregator 按来源优先级 + 置信度决定保留/丢弃
/// - SL/TP 可以是 None（交给上层统一管理）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signal {
    pub symbol: String,
    pub side: Side,
    /// 建议入场价（限价单参考；None = 市价）
    pub entry_price: Option<f64>,
    pub stop_loss: Option<f64>,
    pub take_profit: Option<f64>,
    /// 0.0~1.0，越高越确定。Aggregator 用于冲突解决。
    pub confidence: f64,
    /// 信号来源：btp1 / btp2 / gravity / resistance / ...
    pub source: String,
    /// 人类可读的触发原因（用于 trace 与日志）。
    pub reason: String,
    /// 该信号的毫秒时间戳（用于冷却与合并窗口）。
    pub ts_ms: i64,
    /// 叠加权重（重力加仓等二次信号：1.0 = 首笔；1.5 = 加 50%；2.0 = 加倍）。
    pub stack_weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenOrder {
    pub symbol: String,
    pub side: Side,
    pub price: f64,
    pub size: f64,
    pub reduce_only: bool,
    /// 放置该挂单的策略原因码（用于去重；交易所侧无此字段时置空）。
    pub reason: String,
    /// 该挂单被策略放置时的毫秒时间戳（用于 TTL 与去重）。
    pub ts_ms: i64,
}

/// K 线窗口（已按时间升序）：1m K 线，最后一根必须是已收盘 K 线。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candle {
    pub ts_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// 合约规格（Python 从 instruments 透传；缺规格即 fail closed）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentSpec {
    /// 每张合约的基础币数量。
    pub ct_val: f64,
    /// 张数步长。
    pub lot_sz: f64,
    /// 最小张数。
    pub min_sz: f64,
    /// 价格最小变动。
    pub tick_sz: f64,
    /// 交易所允许的最大杠杆；<=0 表示未知（BTP1 会 fail closed）。
    #[serde(default)]
    pub max_lever: f64,
    /// 仓位档位（含维持保证金率）；空 = 未知（BTP1 会 fail closed）。
    #[serde(default)]
    pub mmr_tiers: Vec<MmrTier>,
}

/// 交易所仓位档位：按持仓量（基础币）分档给出 MMR 与最大杠杆。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MmrTier {
    /// 该档覆盖的最大持仓量（基础币数量）；最后一档可用 f64::INFINITY。
    pub max_base: f64,
    /// 维持保证金率（小数，例如 0.005）。
    pub mmr: f64,
    /// 该档允许的最大杠杆。
    pub max_lever: f64,
}

/// 最近的开仓成交（只含开仓，不含平仓）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FillRecord {
    pub symbol: String,
    pub ts_ms: i64,
    pub price: f64,
    /// 开仓方向：buy → Long，sell → Short。
    pub side: Side,
}

/// 阻力带运行态：由 Python journal 持久化，Rust 只读。
/// 缺失时调用方必须按 fail-closed 构造（loss_reduce 阶段置满，不再自动减仓）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BandRuntimeState {
    pub cycle_id: String,
    pub lock_used: bool,
    /// 已执行到第几档亏损减仓（0=未减，3=三档都已触发）；多空分账。
    #[serde(default)]
    pub loss_reduce_stage_long: u8,
    #[serde(default)]
    pub loss_reduce_stage_short: u8,
    /// 已执行到第几档盈利止盈（0~3）；多空分账。
    #[serde(default)]
    pub profit_take_stage_long: u8,
    #[serde(default)]
    pub profit_take_stage_short: u8,
    pub lock_started_ms: i64,
    pub unlock_stage: u8,
}

impl BandRuntimeState {
    pub fn fail_closed() -> Self {
        Self {
            cycle_id: String::new(),
            lock_used: true,
            loss_reduce_stage_long: 3,
            loss_reduce_stage_short: 3,
            profit_take_stage_long: 3,
            profit_take_stage_short: 3,
            lock_started_ms: 0,
            unlock_stage: 0,
        }
    }
}

/// 决策唯一输入：完整状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub timestamp_ms: i64,
    pub balance_usdt: f64,
    /// 可用权益（OKX availEq）：保证金上限按它计算，已冻结的保证金不重复占用。
    /// 缺省时退化为 `balance_usdt`（回测与旧调用方）。
    #[serde(default)]
    pub available_usdt: Option<f64>,
    pub equity_peak_usdt: f64,
    pub budget_base_usdt: f64,
    pub tickers: Vec<Ticker>,
    /// 每 symbol 的真实 1 秒成交价序列（升序）。
    pub price_samples: HashMap<String, Vec<PriceSample>>,
    /// 实盘为 true：缺/旧/不连续秒级数据时禁止新开仓与加仓。
    pub require_realtime_entry_fast: bool,
    pub positions: Vec<Position>,
    /// 策略归属持仓（slice 账本）：谁成交多少、谁就该离多少。
    /// 由 Python（实盘，按 clOrdId 前缀）与回测（按 order.reason 前缀）写入，Rust 只读。
    /// 空缺省为空 = 归属未知，调用方只能按净仓保守处理。
    #[serde(default)]
    pub strategy_positions: Vec<StrategyPosition>,
    pub open_orders: Vec<OpenOrder>,
    /// 每 symbol 的 1m K 线窗口（升序，最后一根必须是已收盘 K 线）。
    pub candles: HashMap<String, Vec<Candle>>,
    /// 每 symbol 的合约规格。
    pub instruments: HashMap<String, InstrumentSpec>,
    /// 已解析到 分组×方向 的参数（由 Python 配置层归一化后透传）。
    pub params: StrategySet,
    /// 最近的开仓成交（Python 从交易所成交记录读取，回测逐笔同步）。
    pub recent_fills: Vec<FillRecord>,
    /// 引擎启动时间戳（Python 塞的 Unix ms；回测/旧调用方缺省时为 0）。
    #[serde(default)]
    pub engine_start_ms: i64,
    /// 账户仓位模式：net_mode / long_short_mode。None/旧快照按净仓处理。
    #[serde(default)]
    pub pos_mode: Option<String>,
    /// 阻力带运行态（Python journal 持久化）；缺失时 Rust fail closed。
    #[serde(default)]
    pub band_state: HashMap<String, BandRuntimeState>,
    /// BTP1 运行态（Python 持久化）：只保存上次平仓时刻，用于平仓后对齐到下一个 5 分钟整点。
    #[serde(default)]
    pub btp1_state: HashMap<String, Btp1RuntimeState>,
    /// 各 source 历史统计（Python 累计后塞进来；Rust 只读用于 KellySizer）。
    /// key = "btp1" / "btp2" / "btp1+btp2" 等联合标识
    /// value = (win_rate, payoff_ratio, sample_count)
    #[serde(default)]
    pub source_stats: HashMap<String, (f64, f64, i64)>,
}

/// BTP1 运行态：仅保存“上次平仓时刻”，决策其余部分全部由 K 线 + 交易所状态推导。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Btp1RuntimeState {
    /// 上一次平仓时刻（毫秒）；0 = 从未持仓。平仓后必须等到它之后的第一个 5 分钟整点。
    #[serde(default)]
    pub last_exit_ms: i64,
    /// 当前仓位是否属于 BTP1（Python 在开仓成交后写入，平仓后清空）。
    #[serde(default)]
    pub active_side: Option<Side>,
    /// 上一次**止盈成交**（btp1_tp）的时刻；失败箱体计数从这里重新起算。
    #[serde(default)]
    pub last_tp_ms: i64,
    /// 单信号在线统计（重启归零）。键 = s1…s9 / s9u / s9d。
    #[serde(default)]
    pub signal_stats: HashMap<String, Btp1SignalStat>,
}

/// 单信号在线统计：wins / n / 平均盈利 / 平均亏损（亏损记正数）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Btp1SignalStat {
    #[serde(default)]
    pub wins: u32,
    #[serde(default)]
    pub n: u32,
    #[serde(default)]
    pub gross_win: f64,
    #[serde(default)]
    pub gross_loss: f64,
    /// 最近若干笔胜负（true=胜），用于 `signal_stat_window > 0` 的滚动窗口。
    #[serde(default)]
    pub recent: Vec<bool>,
}

// ---------------------------------------------------------------------------
// 参数契约（strict serde：缺字段即反序列化失败，无默认值）
// ---------------------------------------------------------------------------

/// 策略集合。当前无策略；保留分组/杠杆字段供新策略接入。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategySet {
    pub symbols: Vec<SymbolStrategy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolStrategy {
    pub symbol: String,
    /// 所属 coin_groups 组名。
    pub group: String,
    pub leverage: f64,
    /// 新策略参数；None = 未配置（等价于关闭）。
    /// 结构上允许缺省，但一旦存在，内部字段必须完整（strict serde）。
    #[serde(default)]
    pub resistance_band: Option<ResistanceBandParams>,
    /// BTP1 剥头皮策略参数；None = 未配置（等价于关闭）。
    /// 与 resistance_band 同一币种互斥（配置层校验）。
    #[serde(default)]
    pub btp1: Option<Btp1Params>,
    /// BTP2 斐波那契趋势入场策略参数；None = 未配置（等价于关闭）。
    /// 与 btp1 不互斥（同一币种可同时启用 BTP1 + BTP2）。
    #[serde(default)]
    pub btp2: Option<Btp2Params>,
}

/// BTP1 1m 箱体突破剥头皮参数。
///
/// 时间箱固定按 5 分钟整点对齐：箱体 = 5 根 1m，突破只认收盘价，
/// 下一根开盘限价入场，止损放在突破 K 线另一端，止盈 = 1.5R。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Btp1Params {
    pub enabled: bool,
    /// 箱体根数（5 根 1m = 一个 5 分钟块）。
    pub box_bars: usize,
    /// 箱体后最多监控的根数（5 根；用完即把监控块当作下一箱体）。
    pub monitor_bars: usize,
    /// 止盈盈亏比倍数（默认 1.5）。
    pub rr: f64,
    /// 单笔保证金占可用权益比例（默认 0.30）。
    pub margin_frac: f64,
    /// 固定单笔保证金（USDT）；>0 时优先于 margin_frac（0 = 关闭）。
    pub fixed_margin_usdt: f64,
    /// 自适应杠杆下限（低于它不入场）。
    pub leverage_min: f64,
    /// 自适应杠杆上限。
    pub leverage_max: f64,
    /// 止损之外预留的缓冲（价格比例，覆盖手续费/资金费/标记价偏差）。
    pub buffer_pct: f64,
    /// 限价入场相对现价的让步（bps，正数=更优价格）。
    pub entry_offset_bps: f64,
    /// 入场限价单存活时间（毫秒）；超时撤单，等下一个 5 分钟块。
    pub entry_ttl_ms: i64,
    /// 账户总保证金上限占可用权益比例。
    pub max_gross_margin_frac: f64,
    /// 箱体高度占现价的最小比例；低于该值视为无效箱体（0 = 仅排除高度为 0）。
    pub min_box_pct: f64,
    /// 浮盈达到多少 R 后把止损移到保本价（<=0 表示关闭）。
    pub be_trigger_r: f64,
    /// 保本止损相对入场价的缓冲（bps，覆盖双边手续费/滑点）。
    pub be_buffer_bps: f64,
    /// 近突破容差（bps）：收盘距箱体沿该范围内、且前序 K 线极值也接近时算突破（0 = 关闭）。
    pub near_breakout_bps: f64,
    /// 近突破 K 线的最小实体占比（实体/全幅，0.5 = 50%）。
    pub near_min_body_frac: f64,
    /// 箱体趋势最小涨跌幅（百分数，0.05 = 0.05%）：本箱收盘相对上一箱收盘不足该值不判趋势。
    pub box_trend_min_pct: f64,
    /// 两触入场：监控块已收盘部分触碰上一箱对应沿 ≥ touch_min_count 次后，
    /// 在监控块最后一根预挂沿价限价单，最后一根触碰即成交。
    pub touch_entry_enabled: bool,
    /// 两触入场的最小触碰次数（≥2）。
    pub touch_min_count: usize,
    /// R 口径：entry_stop（现行）/ avg_open_extreme（口径 A）。
    pub r_mode: String,
    /// 成本闸门：1.5R 毛止盈距离至少覆盖的手续费+滑点（bps，0 = 关闭）。
    pub min_tp_bps: f64,
    /// 是否启用弱突破的斐波那契回撤入场。
    pub fib_enabled: bool,
    /// 斐波那契回撤比例（0–1，常用 0.382 / 0.5 / 0.618）。
    pub fib_ratio: f64,
    /// 指标极值离场（RSI/KDJ 共振 + 浮盈）。
    pub indicator_exit_enabled: bool,
    /// 三条 RSI（Wilder）周期：6 / 12 / 24。
    pub rsi_periods: Vec<usize>,
    /// 至少 N 条 RSI 同时进入极值区，才与 KDJ 共振。
    pub rsi_extreme_min_count: usize,
    pub rsi_overbought: f64,
    pub rsi_oversold: f64,
    pub kdj_n: usize,
    pub kdj_k_smooth: usize,
    pub kdj_d_smooth: usize,
    pub kdj_warmup_bars: usize,
    pub kdj_over: f64,
    pub kdj_under: f64,
    pub indicator_exit_offset_bps: f64,
    pub indicator_exit_cancel_bars: usize,
    /// RSI 尖峰形态 / 价格-RSI 背离离场。
    pub rsi_pattern_enabled: bool,
    pub rsi_spike_lookback: usize,
    pub rsi_spike_min_delta: f64,
    pub rsi_pattern_n: usize,
    pub rsi_pattern_min_reversals: usize,
    pub div_lookback: usize,
    pub div_min_price_bps: f64,
    pub div_min_rsi_delta: f64,
    pub div_confirm_bars: usize,
    pub div_min_profit_bps: f64,
    pub div_cancel_bars: usize,
    pub div_exit_offset_bps: f64,
    /// 转折点提前离场：收盘回到上一箱体内部 + 放量 + 相对前两箱体创新极值。
    pub reversal_exit_enabled: bool,
    pub reversal_fib_levels: Vec<f64>,
    pub reversal_fib_tol: f64,
    pub reversal_vol_mult: f64,
    pub reversal_lookback_boxes: usize,
    pub reversal_min_profit_bps: f64,
    pub reversal_exit_offset_bps: f64,
    pub reversal_confirm_bars: usize,
    /// 盈利暴增后转为动态止盈（Runner）。
    pub runner_enabled: bool,
    pub runner_trigger_r: f64,
    pub runner_trigger_bars: usize,
    pub runner_trigger_roe_pct: f64,
    pub runner_stall_tol_pct: f64,
    /// 突破进行时预测入场。
    pub pred_entry_enabled: bool,
    pub pred_min_progress: f64,
    pub pred_min_break_bps: f64,
    pub pred_min_move_bps: f64,
    pub pred_high_frac: f64,
    pub pred_max_sample_age_ms: i64,
    pub pred_entry_ttl_ms: i64,
    /// 整点重力节点与同向放大仓位。
    pub gravity_enabled: bool,
    pub gravity_nodes_min: Vec<usize>,
    pub gravity_boost_mult: f64,
    pub gravity_boost_min_ratio: f64,
    /// 1 秒级限价挂撤（开仓/提前离场）。
    pub entry_quote_enabled: bool,
    pub entry_quote_interval_ms: i64,
    pub entry_quote_until_bar_close: bool,
    pub entry_max_replaces_per_bar: usize,
    pub entry_quote_offset_bps: f64,
    pub entry_partial_fill_accept: bool,
    pub exit_quote_enabled: bool,
    pub exit_quote_interval_ms: i64,
    pub exit_quote_offset_bps: f64,
    /// 入场后第 N 根 1m 开盘时间止损；Runner 用独立上限。
    pub time_stop_enabled: bool,
    pub time_stop_bars: usize,
    pub time_stop_runner_bars: usize,
    pub time_stop_exit_offset_bps: f64,
    /// 量能 V 型 + 量价同时衰竭离场。
    pub vol_shape_exit_enabled: bool,
    pub vol_peak_ratio: f64,
    pub vol_valley_ratio: f64,
    pub vol_shape_max_bars: usize,
    pub vol_shape_confirm_bars: usize,
    /// 严格突破必须越过箱体沿的最小 bps（0 = 关闭）。
    pub min_breakout_bps: f64,
    /// 信号在线胜率 + 叠加 + 分数凯莉仓位。
    pub signal_sizing_enabled: bool,
    pub signal_min_samples: u32,
    pub signal_prior_alpha: f64,
    pub signal_prior_beta: f64,
    pub signal_stat_window: usize,
    pub stack_corr_lambda: f64,
    pub kelly_fraction: f64,
    pub kelly_min_mult: f64,
    pub kelly_max_mult: f64,
    pub kelly_min_p_eff: f64,
    pub failed_box_threshold: usize,
    /// 同向叠加：一个持仓最多容纳的入场笔数（含首笔）；1 = 持仓期间不再开新仓。
    pub max_stack_entries: usize,
}

/// BTP2 斐波那契箱体趋势入场参数。
///
/// 与 BTP1 并行：BTP1 看监控块突破，BTP2 看已知箱体叠合形态 → 趋势 → 运行中箱体企稳。
/// 入场时机更早（运行中箱体内部企稳时挂单），止损固定在 fib 50%，可选对冲保护。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Btp2Params {
    pub enabled: bool,

    // ---- 箱体趋势判定 ----
    /// 箱体宽度 ≥ min_atr_ratio × ATR_1m 才合格。
    pub min_atr_ratio: f64,
    /// ATR 周期（1m K 线根数）。
    pub atr_n: usize,
    /// 振幅统计窗口（最近 N 根已收盘 5m，周期加权）。
    pub amp_n: usize,

    // ---- 虚拟箱体 ----
    /// 虚拟箱体最小高度 = vbox_min_ratio × 加权平均振幅。
    pub vbox_min_ratio: f64,
    /// 路径 B（50% 挂单）止损：箱体沿外扩（× R）。
    pub vbox_stop_ext: f64,
    /// 长影判据：影线 > shadow_body_ratio × 实体。
    pub shadow_body_ratio: f64,
    /// 中位回归形态容差（× R）。
    pub sc2_mid_tol: f64,
    /// 单笔风险上限（× R），超过即拒绝。
    pub max_risk_ratio: f64,

    // ---- 入场形态 ----
    /// 统一容差（bps）：铁底/铁顶极值判定。
    pub tolerance_bps: f64,
    /// 入场限价相对目标价的让步（bps）。
    pub entry_offset_bps: f64,
    /// 止盈 R 倍数。
    pub tp_r_multiple: f64,

    // ---- 回测 ----
    /// 预拉已知箱体数（≥ 2 才能判定趋势）。
    pub warmup_boxes: usize,
}

/// 阻力带策略参数（扁平结构，四层模块只读取各自需要的字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResistanceBandParams {
    pub enabled: bool,

    // features
    pub ema_fast: usize,
    pub ema_slow: usize,
    pub macd_fast: usize,
    pub macd_slow: usize,
    pub macd_signal: usize,
    pub kdj_n: usize,
    pub atr_n: usize,
    pub atr_rank_n: usize,
    /// 单根 1m K 线振幅（(high-low)/close）超过该百分比即视为超大波动，暂停逆势侧。
    pub vol_spike_1m_pct: f64,
    pub vol_ma_n: usize,
    pub vwap_n: usize,

    // structure
    pub k_atr: f64,
    pub k_sigma: f64,
    pub band_min_bps: f64,
    pub band_max_bps: f64,
    /// 带中枢向现价靠拢的比例（0=纯 EMA 中值，1=完全跟随现价），用于降低趋势滞后。
    pub band_center_follow: f64,
    pub band_containment_min: f64,
    pub touch_min: usize,
    pub skew_norm: f64,
    pub trend_max: f64,
    pub anchor_mode: String,
    pub extreme_lookback_bars: usize,
    pub extreme_quantile: f64,
    pub extreme_confirm_bars: usize,
    /// 极值分位的指数衰减半衰期（15m 根）：越新的高低点权重越高。
    pub extreme_decay_halflife: usize,
    pub ext_buffer_atr: f64,
    pub ext_min_dist_w: f64,
    pub ext_max_dist_w: f64,
    /// 极值轨与现价的最小间距（ATR 倍数）：防止顺势侧轨道贴进噪声。
    pub ext_min_gap_atr: f64,
    /// 趋势不对称强度（按 ER 缩放）：顺势侧收紧、逆势侧放宽。
    pub ext_trend_asym: f64,
    /// 影线/实体标准差的统计窗口（15m 根）。
    pub shadow_sigma_n: usize,
    /// 影线/实体标准差的指数加权半衰期（15m 根）：越新的 K 线权重越高。
    pub shadow_sigma_halflife: usize,
    /// 极值带宽度 = 该系数 × 对应标准差。
    pub shadow_sigma_mult: f64,

    // forecast（预测阻力轨：用窗口尾部方向外推下一轨）
    /// 用于估方向的窗口尾部占比（0~1，乘 vwap_n 得到外推根数）。
    pub forecast_frac: f64,
    /// 预测中枢相对当前中枢的最大偏移（ATR 倍数）。
    pub forecast_max_shift_atr: f64,
    /// 预测轨生效所需的最低置信度。
    pub forecast_min_confidence: f64,
    /// 预测轨取极值的短窗口（15m 根）：越小，波动骤增后轨道修正越快。
    pub forecast_tail_n: usize,

    // trend（趋势偏斜与梯度回撤阶梯）
    /// 趋势偏斜平移幅度（ATR 倍数，按 slope_ema×ER 缩放）。
    pub skew_atr: f64,
    /// 逆势侧确认阈值：15m ER 超过它时逆势带推远并缩仓。
    pub counter_min_er: f64,
    /// 梯度回撤步长（占摆动区间比例，0.125 = 1/8）。
    pub grad_step_frac: f64,
    /// 梯度回撤最小深度（ATR 倍数）。
    pub grad_min_depth_atr: f64,
    /// 强趋势 ER 阈值（只用 1/8、1/4 浅回撤档）。
    pub grad_er_strong: f64,
    /// 弱趋势 ER 阈值（≥ 它才启用梯度阶梯）。
    pub grad_er_weak: f64,
    /// 计算 15m 效率比的窗口根数。
    pub trend_er_n: usize,
    /// 逆势入场：必须越过大摆动极值多少 ATR 才允许反向挂单。
    pub counter_swing_buffer_atr: f64,
    /// 梯度模式下在基础 rung 之外额外允许的追仓档数。
    pub grad_add_rungs: usize,

    // take profit（梯度限价止盈 + 定期重挂）
    /// 止盈梯度档数（按仓位均分）。
    pub tp_levels: usize,
    /// 第一档止盈的最低盈利（bps，覆盖双边手续费与滑点）。
    pub tp_min_profit_bps: f64,
    /// 每档之间的间隔（ATR 倍数）。
    pub tp_step_atr: f64,
    /// 允许重挂止盈的最小间隔（毫秒）；期间不撤不挂。
    pub tp_requote_ms: i64,
    /// 触发重挂的价格偏离阈值（bps）。
    pub tp_requote_bps: f64,

    // entry
    pub entry_ext_depth_atr: f64,
    pub entry_ext_inside_atr: f64,
    pub entry_center_z: f64,
    pub entry_zone_lo: f64,
    pub entry_zone_hi: f64,
    pub entry_sigma_frac: f64,
    pub min_entry_score: f64,
    pub fail_z: f64,
    pub secondary_size_frac: f64,

    // ladder
    pub levels_per_rung: usize,
    pub rung_gap_atr: f64,
    pub rung_sigma_frac: f64,
    pub rung_zone_half_atr: f64,

    // risk / budget
    pub rung_count: usize,
    pub rung_base_margin_usdt: f64,
    pub rung_budget_multiple: f64,
    pub max_symbol_margin_usdt: f64,
    pub max_gross_margin_usdt: f64,
    pub max_level_notional_usdt: f64,
    pub max_spread_bps: f64,

    // management / lock
    /// 亏损分档减仓：三档 ROE 阈值（正数，触发条件为 roe ≤ -阈值）。
    pub loss_reduce_roe_1: f64,
    pub loss_reduce_roe_2: f64,
    pub loss_reduce_roe_3: f64,
    /// 每档减掉“触发时剩余仓位”的比例。
    pub loss_reduce_frac: f64,
    /// 盈利总阀门：ROE ≥ 阈值时全平剩余仓位。
    pub profit_take_roe: f64,
    /// 持仓超时：满 `time_stall_minutes` 分钟后，浮盈仍低于建仓以来峰值（未创新高）时整仓平掉。
    pub time_stall_enabled: bool,
    pub time_stall_minutes: f64,
    pub lock_trigger_roe: f64,
    pub hedge_ratio: f64,
    pub max_hedge_ratio: f64,
    pub lock_slices: usize,
    pub lock_slice_1_frac: f64,
    pub lock_add_atr: f64,
    pub lock_cost_multiple: f64,
    pub lock_fee_bps: f64,
    pub lock_funding_bps: f64,
    pub max_lock_slippage_bps: f64,
    pub unlock_confirm_bars: usize,
    pub unlock_1_frac: f64,
    pub lock_max_bars: usize,
    pub hard_stop_roe: f64,
    pub reentry_cooldown_s: i64,

    // micro（1m 微结构价位修正）
    pub micro_enabled: bool,
    pub micro_ema_fast: usize,
    pub micro_ema_slow: usize,
    pub micro_atr_n: usize,
    pub micro_shift_atr: f64,
    pub micro_clamp_lo_atr: f64,
    pub micro_clamp_hi_atr: f64,
    pub micro_requote_atr: f64,

    // regime（突破确认后切轨）
    pub breakout_confirm_bars: usize,
    pub breakout_buffer_atr: f64,
    pub breakout_vol_ratio: f64,
    pub breakout_retest_depth_atr: f64,
    pub breakout_fail_atr: f64,

    // breakout quality（突破当根的 1m 质量双闸门）
    pub breakout_quality_min_eff: f64,
    pub breakout_quality_max_bar_atr: f64,
    pub breakout_quality_size_frac: f64,
}

/// 未产生委托时的决策原因（诊断通道，不进入执行边界）。
/// 回测把它聚合成决策计数；实盘忽略。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DecisionTrace {
    pub symbol: String,
    /// 原因码（由具体策略定义）。
    pub reason: String,
}

/// 订单意图：原子输出，Python 只执行不修补。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderIntent {
    pub symbol: String,
    pub side: Side,
    pub action: String,     // "place" | "cancel"
    pub order_type: String, // "limit" | "market" | "algo_tp" | "algo_sl" | "trigger"
    pub price: f64,
    pub size: f64,
    pub reduce_only: bool,
    pub reason: String,
    /// 该意图生效时的杠杆倍数（回测强平模拟用；cancel 意图填 0）。
    pub leverage: f64,
    /// 开仓命中的信号编号（s1…s9 / s9u / s9d）；仅开仓意图填写。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
}

#[cfg(test)]
pub mod tests_support {
    use super::{Btp1Params, ResistanceBandParams};

    pub fn btp1_params() -> Btp1Params {
        Btp1Params {
            enabled: true,
            box_bars: 5,
            monitor_bars: 5,
            rr: 1.5,
            margin_frac: 0.30,
            fixed_margin_usdt: 0.0,
            leverage_min: 50.0,
            leverage_max: 100.0,
            buffer_pct: 0.001,
            entry_offset_bps: 1.0,
            entry_ttl_ms: 60_000,
            max_gross_margin_frac: 1.0,
            min_box_pct: 0.0,
            be_trigger_r: 1.2,
            be_buffer_bps: 12.0,
            near_breakout_bps: 2.0,
            near_min_body_frac: 0.5,
            box_trend_min_pct: 0.05,
            touch_entry_enabled: true,
            touch_min_count: 2,
            r_mode: "entry_stop".into(),
            min_tp_bps: 14.0,
            fib_enabled: false,
            fib_ratio: 0.5,
            indicator_exit_enabled: false,
            rsi_periods: vec![6, 12, 24],
            rsi_extreme_min_count: 2,
            rsi_overbought: 70.0,
            rsi_oversold: 30.0,
            kdj_n: 9,
            kdj_k_smooth: 3,
            kdj_d_smooth: 3,
            kdj_warmup_bars: 60,
            kdj_over: 80.0,
            kdj_under: 20.0,
            indicator_exit_offset_bps: 1.0,
            indicator_exit_cancel_bars: 2,
            rsi_pattern_enabled: false,
            rsi_spike_lookback: 8,
            rsi_spike_min_delta: 6.0,
            rsi_pattern_n: 3,
            rsi_pattern_min_reversals: 2,
            div_lookback: 8,
            div_min_price_bps: 5.0,
            div_min_rsi_delta: 3.0,
            div_confirm_bars: 1,
            div_min_profit_bps: 18.0,
            div_cancel_bars: 2,
            div_exit_offset_bps: 1.0,
            runner_enabled: false,
            runner_trigger_r: 1.0,
            runner_trigger_bars: 3,
            runner_trigger_roe_pct: 30.0,
            runner_stall_tol_pct: 0.0,
            pred_entry_enabled: false,
            pred_min_progress: 0.80,
            pred_min_break_bps: 2.0,
            pred_min_move_bps: 10.0,
            pred_high_frac: 0.20,
            pred_max_sample_age_ms: 3000,
            pred_entry_ttl_ms: 5000,
            gravity_enabled: false,
            gravity_nodes_min: vec![0, 30, 45],
            gravity_boost_mult: 1.5,
            gravity_boost_min_ratio: 1.2,
            entry_quote_enabled: false,
            entry_quote_interval_ms: 1000,
            entry_quote_until_bar_close: true,
            entry_max_replaces_per_bar: 60,
            entry_quote_offset_bps: 1.0,
            entry_partial_fill_accept: true,
            exit_quote_enabled: false,
            exit_quote_interval_ms: 1000,
            exit_quote_offset_bps: 1.0,
            time_stop_enabled: false,
            time_stop_bars: 8,
            time_stop_runner_bars: 26,
            time_stop_exit_offset_bps: 1.0,
            vol_shape_exit_enabled: false,
            vol_peak_ratio: 1.2,
            vol_valley_ratio: 0.8,
            vol_shape_max_bars: 6,
            vol_shape_confirm_bars: 2,
            min_breakout_bps: 0.0,
            signal_sizing_enabled: false,
            signal_min_samples: 20,
            signal_prior_alpha: 1.0,
            signal_prior_beta: 1.0,
            signal_stat_window: 0,
            stack_corr_lambda: 0.8,
            kelly_fraction: 0.25,
            kelly_min_mult: 0.0,
            kelly_max_mult: 2.0,
            kelly_min_p_eff: 0.45,
            failed_box_threshold: 3,
            reversal_exit_enabled: true,
            reversal_fib_levels: vec![0.382, 0.5, 0.618],
            reversal_fib_tol: 0.06,
            reversal_vol_mult: 1.2,
            reversal_lookback_boxes: 2,
            reversal_min_profit_bps: -10_000.0,
            reversal_exit_offset_bps: 1.0,
            reversal_confirm_bars: 1,
            max_stack_entries: 1,
        }
    }

    pub fn params() -> ResistanceBandParams {
        ResistanceBandParams {
            enabled: true,
            ema_fast: 3,
            ema_slow: 5,
            macd_fast: 3,
            macd_slow: 5,
            macd_signal: 2,
            kdj_n: 3,
            atr_n: 3,
            atr_rank_n: 5,
            vol_spike_1m_pct: 1.0,
            vol_ma_n: 3,
            vwap_n: 5,
            k_atr: 1.0,
            k_sigma: 1.0,
            band_min_bps: 1.0,
            band_max_bps: 10000.0,
            band_center_follow: 0.0,
            band_containment_min: 0.5,
            touch_min: 1,
            skew_norm: 1.0,
            trend_max: 10.0,
            anchor_mode: "extreme".into(),
            extreme_lookback_bars: 5,
            extreme_quantile: 0.05,
            extreme_confirm_bars: 1,
            extreme_decay_halflife: 32,
            ext_buffer_atr: 0.05,
            ext_min_dist_w: 0.1,
            ext_max_dist_w: 10.0,
            ext_min_gap_atr: 0.1,
            ext_trend_asym: 0.0,
            shadow_sigma_n: 32,
            shadow_sigma_halflife: 16,
            shadow_sigma_mult: 1.0,
            forecast_frac: 0.25,
            forecast_max_shift_atr: 0.6,
            forecast_min_confidence: 0.55,
            forecast_tail_n: 8,
            skew_atr: 0.5,
            counter_min_er: 0.4,
            grad_step_frac: 0.125,
            grad_min_depth_atr: 0.15,
            grad_er_strong: 0.5,
            grad_er_weak: 0.3,
            trend_er_n: 32,
            counter_swing_buffer_atr: 0.25,
            grad_add_rungs: 2,
            tp_levels: 3,
            tp_min_profit_bps: 12.0,
            tp_step_atr: 0.5,
            tp_requote_ms: 30_000,
            tp_requote_bps: 5.0,
            entry_ext_depth_atr: 0.35,
            entry_ext_inside_atr: 0.15,
            entry_center_z: 1.0,
            entry_zone_lo: 0.8,
            entry_zone_hi: 1.15,
            entry_sigma_frac: 0.18,
            min_entry_score: 0.6,
            fail_z: 2.1,
            secondary_size_frac: 0.3,
            levels_per_rung: 3,
            rung_gap_atr: 0.45,
            rung_sigma_frac: 0.12,
            rung_zone_half_atr: 0.18,
            rung_count: 4,
            rung_base_margin_usdt: 5.0,
            rung_budget_multiple: 1.0,
            max_symbol_margin_usdt: 30.0,
            max_gross_margin_usdt: 45.0,
            max_level_notional_usdt: 10.0,
            max_spread_bps: 8.0,
            loss_reduce_roe_1: 20.0,
            loss_reduce_roe_2: 40.0,
            loss_reduce_roe_3: 60.0,
            loss_reduce_frac: 0.3333,
            profit_take_roe: 80.0,
            time_stall_enabled: true,
            time_stall_minutes: 30.0,
            lock_trigger_roe: 12.0,
            hedge_ratio: 0.5,
            max_hedge_ratio: 0.6,
            lock_slices: 2,
            lock_slice_1_frac: 0.6,
            lock_add_atr: 0.25,
            lock_cost_multiple: 2.0,
            lock_fee_bps: 8.0,
            lock_funding_bps: 2.0,
            max_lock_slippage_bps: 15.0,
            unlock_confirm_bars: 2,
            unlock_1_frac: 0.5,
            lock_max_bars: 60,
            hard_stop_roe: 18.0,
            reentry_cooldown_s: 900,
            micro_enabled: true,
            micro_ema_fast: 8,
            micro_ema_slow: 21,
            micro_atr_n: 14,
            micro_shift_atr: 0.25,
            micro_clamp_lo_atr: 0.20,
            micro_clamp_hi_atr: 0.50,
            micro_requote_atr: 0.05,
            breakout_confirm_bars: 2,
            breakout_buffer_atr: 0.25,
            breakout_vol_ratio: 1.5,
            breakout_retest_depth_atr: 0.20,
            breakout_fail_atr: 0.80,
            breakout_quality_min_eff: 0.20,
            breakout_quality_max_bar_atr: 3.0,
            breakout_quality_size_frac: 0.5,
        }
    }
}
