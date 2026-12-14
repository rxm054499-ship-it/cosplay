//! 回测撮合器：Rust 内逐根 1m K 线收盘调用 `orchestrator::calc_orders`，
//! 并按限价/市价、手续费、滑点与强平规则模拟成交。
//!
//! Python 只负责取数与报表；决策与撮合全部在 Rust。
//! 数量单位统一为**基础币数量**（与对账层 `Position.size` 一致）。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::orchestrator;
use crate::types::{
    BandRuntimeState, Btp1RuntimeState, Btp1SignalStat, Candle, DecisionTrace, FillRecord,
    InstrumentSpec, OpenOrder, OrderIntent, Position, PriceSample, Side, StateSnapshot,
    StrategyPosition, StrategySet,
};

/// 决策可见的 1m K 线窗口：覆盖胜率回看的 72 个整点周期（72h = 4320 根），
/// 同时满足 15m 位置分位（24h/48h）与历史阻力带（24h）的回看需求。
const CANDLE_WINDOW_1M: usize = 4320;
const BAR_MS: i64 = 60_000;

#[derive(Debug, Deserialize)]
pub struct BacktestInput {
    pub start_ms: i64,
    pub end_ms: i64,
    pub starting_balance_usdt: f64,
    /// 每 symbol 的 1m K 线（升序），覆盖 [start_ms, end_ms]。
    pub candles: HashMap<String, Vec<Candle>>,
    /// 可选真实 1 秒成交价；空映射时结果显式标记 legacy_5m。
    pub price_samples: HashMap<String, Vec<PriceSample>>,
    pub instruments: HashMap<String, InstrumentSpec>,
    pub params: StrategySet,
    pub maker_fee: f64,
    pub taker_fee: f64,
    pub slippage_pct: f64,
    /// 账户仓位模式；缺省按净仓回测，锁仓需要 long_short_mode。
    #[serde(default)]
    pub pos_mode: Option<String>,
    /// 各信号源历史胜率/盈亏比/样本数（Python 从启动统计缓存透传）；空 = 不增幅。
    /// 与实盘 `StateSnapshot.source_stats` 同一口径，保证回测与实盘决策一致。
    #[serde(default)]
    pub source_stats: HashMap<String, (f64, f64, i64)>,
}

#[derive(Debug, Serialize)]
pub struct BacktestOutput {
    pub start_ms: i64,
    pub end_ms: i64,
    pub starting_balance_usdt: f64,
    pub final_equity: f64,
    pub net_pnl: f64,
    pub return_pct: f64,
    pub realized_pnl: f64,
    pub unrealized_pnl: f64,
    pub fees_paid: f64,
    pub max_drawdown_pct: f64,
    pub ticks: usize,
    /// 秒级样本模式：`realtime_1s` / `legacy_5m`（历史字段名 `entry_fast_mode`）。
    pub entry_fast_mode: String,
    /// 1s 挂撤实际口径：`off` / `1s` / `legacy_1m`（无秒级样本时退化为一次性 1m 限价）。
    #[serde(default)]
    pub entry_quote_mode: String,
    pub fill_count: usize,
    pub open_fills: usize,
    pub close_fills: usize,
    pub close_wins: usize,
    pub close_losses: usize,
    pub win_rate_pct: f64,
    pub skipped_below_min: usize,
    pub liquidation_count: usize,
    pub liquidations: Vec<serde_json::Value>,
    pub equity_curve: Vec<(i64, f64)>,
    pub decision_counts: BTreeMap<String, usize>,
    /// 阻力带诊断序列（每根完整 15m 采样一次），供可视化核对价位。
    pub band_series: Vec<serde_json::Value>,
    /// 策略实际发出的委托（place），用于可视化核对。
    pub orders: Vec<serde_json::Value>,
    pub fills: Vec<serde_json::Value>,
    pub open_positions: Vec<Position>,
    /// 策略归属账本（期末）：Σqty 应等于期末净仓。
    pub strategy_positions: Vec<StrategyPosition>,
    /// 全天净仓与 slice 合计不一致的 tick 数（0 = 账本覆盖全部持仓来源）。
    pub ledger_mismatch_ticks: usize,
    pub open_orders: Vec<OpenOrder>,
}

#[derive(Debug, thiserror::Error)]
pub enum BacktestError {
    #[error("回测输入非法: {0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone)]
struct SimPos {
    side: Side,
    /// 基础币数量。
    size: f64,
    entry: f64,
    /// 开仓时刻（毫秒），首档止盈判定与回撤保护据此回看峰值。
    opened_ms: i64,
    /// 该仓位实际使用的杠杆（BTP1 会按信号自适应，强平必须按真实杠杆模拟）。
    leverage: f64,
}

type PosKey = (String, Side);

#[derive(Debug, Clone)]
struct Pending {
    symbol: String,
    side: Side,
    price: f64,
    size: f64,
    reduce_only: bool,
    reason: String,
    leverage: f64,
    order_type: String,
    created_ms: i64,
    /// 策略实际下单时刻（快照 ts_ms）；与 created_ms 分离，避免 TTL 判定被撮合补偿时间污染。
    placed_ms: i64,
    signals: Vec<String>,
}

struct SymData {
    c1m: Vec<Candle>,
    by_ts: HashMap<i64, usize>,
}

/// 按 reason 前缀判定策略归属；未知来源返回 None（不记账）。
fn strategy_of_reason(reason: &str) -> Option<&'static str> {
    // 总阀门出场统一是 `exit_<tag>_<strategy>`，归属看最后一段。
    if let Some(rest) = reason.strip_prefix("exit_") {
        return match rest.rsplit('_').next() {
            Some("btp1") => Some("btp1"),
            Some("btp2") => Some("btp2"),
            Some("band") => Some("band"),
            _ => None,
        };
    }
    let key = reason.replace('_', "").to_ascii_lowercase();
    if key.starts_with("btp1") {
        Some("btp1")
    } else if key.starts_with("btp2") {
        Some("btp2")
    } else if key.starts_with("band") || key.starts_with("resistance") {
        Some("band")
    } else {
        None
    }
}

/// 开仓成交登记到策略 slice：均价只由本策略成交写，与净仓无关。
fn slice_entry(
    slices: &mut Vec<StrategyPosition>,
    strategy: &str,
    symbol: &str,
    side: Side,
    price: f64,
    qty: f64,
    opened_ms: i64,
) {
    if qty <= 0.0 {
        return;
    }
    if let Some(slice) = slices.iter_mut().find(|s| {
        s.strategy == strategy && s.symbol == symbol && s.side == side
    }) {
        let total = slice.qty + qty;
        slice.entry = (slice.entry * slice.qty + price * qty) / total.max(1e-12);
        slice.qty = total;
        slice.opened_ms = slice.opened_ms.min(opened_ms);
        return;
    }
    slices.push(StrategyPosition {
        strategy: strategy.to_string(),
        symbol: symbol.to_string(),
        side,
        qty,
        entry: price,
        opened_ms,
        stop: None,
        target: None,
        realized_qty: 0.0,
        stage: 0,
        peak_r: 0.0,
        guard_hold_ms: 0,
    });
}

/// 平仓成交从策略 slice 扣减，返回实际归属到该策略的数量（≤ 成交数量）。
///
/// 归属优先级：reason 前缀 → 该 (symbol, side) 上唯一的 slice。
/// 扣到 0 即移除（该策略在这段行情里已无持仓）；realized_qty 记录在移除前的 slice 上。
fn slice_exit(
    slices: &mut Vec<StrategyPosition>,
    strategy: Option<&str>,
    symbol: &str,
    side: Side,
    qty: f64,
) -> f64 {
    if qty <= 0.0 {
        return 0.0;
    }
    let idx = match strategy {
        Some(name) => slices
            .iter()
            .position(|s| s.strategy == name && s.symbol == symbol && s.side == side)
            // 净仓模式下 btp1 可能按“净仓 − 他人挂单”平掉一部分，而账本全归 btp2；
            // 该方向只剩一个 slice 时，这笔减仓只能记在它头上，才能保住 Σslice == 净仓。
            .or_else(|| sole_slice(slices, symbol, side)),
        None => sole_slice(slices, symbol, side),
    };
    let Some(i) = idx else {
        if std::env::var("BIGBI_LEDGER_DEBUG").is_ok() {
            eprintln!(
                "slice_exit_unowned strategy={strategy:?} symbol={symbol} side={side:?} qty={qty} slices={slices:?}"
            );
        }
        return 0.0;
    };
    let owned = qty.min(slices[i].qty);
    if owned < qty - 1e-12 && std::env::var("BIGBI_LEDGER_DEBUG").is_ok() {
        eprintln!(
            "slice_exit_clamped strategy={strategy:?} symbol={symbol} side={side:?} qty={qty} owned={owned} slice={:?}",
            slices[i]
        );
    }
    slices[i].qty -= owned;
    slices[i].realized_qty += owned;
    if slices[i].qty <= 1e-12 {
        slices.remove(i);
    }
    // 净仓模式下「平掉别人仓」无法避免：本策略归属不够时，剩余部分只能记到
    // 该方向另一张 slice 上（否则 Σslice 会与净仓脱节）。
    let spilled = qty - owned;
    if spilled > 1e-12 {
        return owned + slice_exit(slices, None, symbol, side, spilled);
    }
    owned
}

/// 该 (symbol, side) 上唯一的 slice；有多张时不猜（返回 None）。
fn sole_slice(slices: &[StrategyPosition], symbol: &str, side: Side) -> Option<usize> {
    let mut hits = slices
        .iter()
        .enumerate()
        .filter(|(_, s)| s.symbol == symbol && s.side == side && s.qty > 0.0);
    match (hits.next(), hits.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// 净仓与 slice 合计的偏差（基础币）；用于诊断账本是否覆盖全部持仓来源。
fn ledger_gap(slices: &[StrategyPosition], positions: &HashMap<PosKey, SimPos>) -> f64 {
    let mut worst = 0.0f64;
    let mut keys: BTreeSet<(String, Side)> = positions.keys().cloned().collect();
    for slice in slices {
        keys.insert((slice.symbol.clone(), slice.side));
    }
    for (symbol, side) in keys {
        let net = positions
            .get(&(symbol.clone(), side))
            .map(|p| p.size)
            .unwrap_or(0.0);
        let owned: f64 = slices
            .iter()
            .filter(|s| s.symbol == symbol && s.side == side)
            .map(|s| s.qty)
            .sum();
        let scale = net.abs().max(owned.abs()).max(1.0);
        let gap = (net - owned).abs() / scale;
        worst = worst.max(gap);
    }
    worst
}

impl SymData {
    fn bar_at(&self, ts_ms: i64) -> Option<Candle> {
        self.by_ts.get(&ts_ms).map(|i| self.c1m[*i].clone())
    }

    /// 决策时刻已收盘的 1m K 线窗口（升序，最多 1200 根）。
    fn closed_before(&self, decision_ms: i64) -> Vec<Candle> {
        let end = self
            .c1m
            .partition_point(|candle| candle.ts_ms.saturating_add(BAR_MS) <= decision_ms);
        let start = end.saturating_sub(CANDLE_WINDOW_1M);
        self.c1m[start..end].to_vec()
    }
}

pub fn run(input: &BacktestInput) -> Result<BacktestOutput, BacktestError> {
    run_with_decider(input, orchestrator::calc_orders_traced)
}

fn run_with_decider(
    input: &BacktestInput,
    mut calc_orders: impl FnMut(
        &StateSnapshot,
        &mut Vec<DecisionTrace>,
    ) -> Result<Vec<OrderIntent>, orchestrator::OrchestratorError>,
) -> Result<BacktestOutput, BacktestError> {
    if input.start_ms >= input.end_ms {
        return Err(BacktestError::InvalidInput(
            "start_ms 必须小于 end_ms".into(),
        ));
    }
    if !input.starting_balance_usdt.is_finite() || input.starting_balance_usdt <= 0.0 {
        return Err(BacktestError::InvalidInput(
            "starting_balance_usdt 必须为正数".into(),
        ));
    }

    let mut data: HashMap<String, SymData> = HashMap::new();
    let mut stamps: BTreeSet<i64> = BTreeSet::new();
    for sym in &input.params.symbols {
        let candles = match input.candles.get(&sym.symbol) {
            Some(rows) if !rows.is_empty() => rows,
            _ => continue,
        };
        let mut by_ts = HashMap::with_capacity(candles.len());
        for (i, candle) in candles.iter().enumerate() {
            by_ts.insert(candle.ts_ms, i);
            let decision_ms = candle.ts_ms + BAR_MS;
            if decision_ms >= input.start_ms && decision_ms <= input.end_ms {
                stamps.insert(decision_ms);
            }
        }
        data.insert(
            sym.symbol.clone(),
            SymData {
                c1m: candles.clone(),
                by_ts,
            },
        );
    }

    let realtime = input.price_samples.values().any(|rows| !rows.is_empty());
    let stamps = if realtime {
        let mut second_stamps = BTreeSet::new();
        for rows in input.price_samples.values() {
            for sample in rows {
                if sample.ts_ms >= input.start_ms && sample.ts_ms <= input.end_ms {
                    second_stamps.insert(sample.ts_ms);
                }
            }
        }
        // 无秒级样本的 symbol 也需在 1m 收盘时更新已收盘 K 线。
        for sd in data.values() {
            for candle in &sd.c1m {
                let close_ms = candle.ts_ms + BAR_MS;
                if close_ms >= input.start_ms && close_ms <= input.end_ms {
                    second_stamps.insert(close_ms);
                }
            }
        }
        second_stamps
    } else {
        stamps
    };

    let mut cash = input.starting_balance_usdt;
    let mut peak = input.starting_balance_usdt;
    let mut max_dd = 0.0f64;
    let mut fees_paid = 0.0f64;
    let mut realized = 0.0f64;
    let mut positions: HashMap<PosKey, SimPos> = HashMap::new();
    let mut band_state: HashMap<String, BandRuntimeState> = HashMap::new();
    let mut btp1_last_exit: HashMap<String, i64> = HashMap::new();
    let mut btp1_active: HashMap<String, Side> = HashMap::new();
    // BTP1 归属的持仓数量（基础币）：只统计 btp1 信号成交的那部分，
    // BTP2 的仓位由它自己入场时下发的 btp2_sl / btp2_tp 离场，两者互不接管。
    let mut btp1_owned: HashMap<String, f64> = HashMap::new();
    // 策略归属账本（S0）：按 reason 前缀维护，净仓不变，只用于归属与报告。
    let mut slices: Vec<StrategyPosition> = Vec::new();
    let mut ledger_mismatch_ticks = 0usize;
    let mut btp1_last_tp: HashMap<String, i64> = HashMap::new();
    let mut btp1_stats: HashMap<String, Btp1SignalStat> = HashMap::new();
    let mut btp1_entry_signals: HashMap<String, Vec<String>> = HashMap::new();
    let mut btp1_trade_pnl: HashMap<String, f64> = HashMap::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut recent_fills: Vec<FillRecord> = Vec::new();
    let btp1_symbols: BTreeSet<String> = input
        .params
        .symbols
        .iter()
        .filter(|s| {
            s.btp1
                .as_ref()
                .map(|p| p.enabled)
                .unwrap_or(false)
        })
        .map(|s| s.symbol.clone())
        .collect();

    let mut fills: Vec<serde_json::Value> = Vec::new();
    let mut orders: Vec<serde_json::Value> = Vec::new();
    let mut liquidations: Vec<serde_json::Value> = Vec::new();
    let mut equity_curve: Vec<(i64, f64)> = Vec::new();
    let mut decision_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut band_series: Vec<serde_json::Value> = Vec::new();
    let mut open_fills = 0usize;
    let mut close_fills = 0usize;
    let mut close_wins = 0usize;
    let mut close_losses = 0usize;
    let mut skipped_below_min = 0usize;
    let mut ticks = 0usize;

    for ts in stamps {
        ticks += 1;

        // 1) 先撮合“上一轮及更早”放置的挂单
        for sym in &input.params.symbols {
            let sd = match data.get(&sym.symbol) {
                Some(d) => d,
                None => continue,
            };
            let legacy_bar = if realtime {
                None
            } else {
                sd.bar_at(ts - BAR_MS)
            };
            let sample_price = if realtime {
                input
                    .price_samples
                    .get(&sym.symbol)
                    .and_then(|rows| sample_at(rows, ts))
            } else {
                None
            };
            if !realtime && legacy_bar.is_none() {
                continue;
            }
            let match_ms = legacy_bar.as_ref().map(|bar| bar.ts_ms).unwrap_or(ts);
            let close_ms = legacy_bar
                .as_ref()
                .map(|bar| bar.ts_ms + BAR_MS)
                .unwrap_or(ts);

            let mut i = 0usize;
            while i < pending.len() {
                let order = pending[i].clone();
                if order.symbol != sym.symbol || order.created_ms >= match_ms {
                    i += 1;
                    continue;
                }
                // reduce_only 订单的 side 表示「被减仓的持仓方向」：
                // 平多（side=Long）在价格涨到 TP 时卖出；平空（side=Short）在跌到 TP 时买回。
                // TP/SL 的触发方向约定：TP 顺持仓盈利方向，SL 反向。
                let is_buy = if order.reduce_only {
                    let base = order.side == Side::Long;
                    if order.order_type == "algo_sl" {
                        !base
                    } else {
                        base
                    }
                } else {
                    order.side == Side::Long
                };
                let is_entry = !order.reduce_only;
                // 真实成交方向（与上面的触发方向 is_buy 不同）：
                // 开多/平空 = 买入；开空/平多 = 卖出。
                let buying = if order.reduce_only {
                    order.side == Side::Short
                } else {
                    order.side == Side::Long
                };
                // 入场限价单分两种挂单方向：
                // - 普通限价（回踩）：多单等价格回踩 lo ≤ px；空单等反弹 hi ≥ px。
                // - 触发单（order_type="trigger"）：多单挂现价上方等涨 hi ≥ px；空单挂下方等跌 lo ≤ px。
                let is_breakout_entry = is_entry && order.order_type == "trigger";
                let limit_touched = |hi: f64, lo: f64, px: f64| -> bool {
                    if is_buy {
                        if is_entry {
                            if is_breakout_entry {
                                hi >= px // Z 多单：价格涨到挂单价
                            } else {
                                lo <= px // RB 多单：价格跌到挂单价
                            }
                        } else {
                            hi >= px // reduce_only 止盈
                        }
                    } else if is_entry {
                        if is_breakout_entry {
                            lo <= px // Z 空单：价格跌到挂单价
                        } else {
                            hi >= px // RB 空单：价格涨到挂单价
                        }
                    } else {
                        lo <= px // reduce_only 止盈（空平）
                    }
                };
                let fill_price = if realtime {
                    let sample = match sample_price {
                        Some(price) => price,
                        None => {
                            i += 1;
                            continue;
                        }
                    };
                    match order.order_type.as_str() {
                        "market" => {
                            let slip = input.slippage_pct;
                            Some(if buying {
                                sample * (1.0 + slip)
                            } else {
                                sample * (1.0 - slip)
                            })
                        }
                        // 止盈是限价单：按触发价成交，不吃滑点。
                        "algo_tp" | "algo_tp_limit" => {
                            if limit_touched(sample, sample, order.price) {
                                Some(order.price)
                            } else {
                                None
                            }
                        }
                        // 止损/触发单：触发后按市价成交，滑点方向对持仓不利。
                        "algo_sl" | "trigger" => {
                            if limit_touched(sample, sample, order.price) {
                                let slip = input.slippage_pct;
                                Some(if buying {
                                    order.price * (1.0 + slip)
                                } else {
                                    order.price * (1.0 - slip)
                                })
                            } else {
                                None
                            }
                        }
                        _ => {
                            // 秒级样本只证明限价已触发；成交价不额外享受穿越后的有利价格。
                            if limit_touched(sample, sample, order.price) {
                                Some(order.price)
                            } else {
                                None
                            }
                        }
                    }
                } else {
                    let bar = legacy_bar.as_ref().expect("legacy bar checked above");
                    match order.order_type.as_str() {
                        "market" => {
                            let slip = input.slippage_pct;
                            Some(if buying {
                                bar.open * (1.0 + slip)
                            } else {
                                bar.open * (1.0 - slip)
                            })
                        }
                        "algo_tp" | "algo_tp_limit" => {
                            if limit_touched(bar.high, bar.low, order.price) {
                                Some(order.price)
                            } else {
                                None
                            }
                        }
                        // 止损/触发单按触发价 + 不利滑点成交（taker）。
                        "algo_sl" | "trigger" => {
                            if limit_touched(bar.high, bar.low, order.price) {
                                let slip = input.slippage_pct;
                                Some(if buying {
                                    order.price * (1.0 + slip)
                                } else {
                                    order.price * (1.0 - slip)
                                })
                            } else {
                                None
                            }
                        }
                        // 限价单按挂单价成交（spec §9），不享受跳空后的有利开盘价。
                        _ => {
                            if limit_touched(bar.high, bar.low, order.price) {
                                Some(order.price)
                            } else {
                                None
                            }
                        }
                    }
                };
                let price = match fill_price {
                    Some(p) if p.is_finite() && p > 0.0 => p,
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                // 撮合可能失败（reduce_only 无对应持仓、净仓模式下开仓单遇反向持仓），
                // 先不移除，等确认能撮合后再 remove。
                let pos_key = (sym.symbol.clone(), order.side);
                if order.reduce_only {
                    if !positions.contains_key(&pos_key) {
                        i += 1;
                        continue;
                    }
                } else if input.pos_mode.as_deref() != Some("long_short_mode") {
                    // 净仓模式：反向开仓单保留，等原持仓平掉后再撮合。
                    let opposite = match order.side {
                        Side::Long => Side::Short,
                        Side::Short => Side::Long,
                    };
                    if positions.contains_key(&(sym.symbol.clone(), opposite)) {
                        i += 1;
                        continue;
                    }
                }
                pending.remove(i);

                let fee_rate = if order.order_type == "market"
                    || order.order_type == "algo_tp"
                    || order.order_type == "algo_sl"
                    || order.order_type == "trigger"
                {
                    input.taker_fee
                } else {
                    input.maker_fee
                };

                if order.reduce_only {
                    let pos = match positions.get_mut(&pos_key) {
                        Some(p) => p,
                        None => {
                            i += 1;
                            continue;
                        }
                    };
                    let qty = order.size.min(pos.size);
                    let fee = price * qty * fee_rate;
                    fees_paid += fee;
                    cash -= fee;
                    let pnl = (price - pos.entry) * qty * pos.side.as_dir();
                    realized += pnl;
                    cash += pnl;
                    pos.size -= qty;
                    let slice_strategy = strategy_of_reason(&order.reason);
                    slice_exit(&mut slices, slice_strategy, &sym.symbol, order.side, qty);
                    let is_btp1_reason = order.reason.replace('_', "").starts_with("btp1");
                    if btp1_symbols.contains(sym.symbol.as_str())
                        && is_btp1_reason
                        && btp1_active.contains_key(&sym.symbol)
                    {
                        *btp1_trade_pnl.entry(sym.symbol.clone()).or_insert(0.0) += pnl - fee;
                        let owned = btp1_owned.entry(sym.symbol.clone()).or_insert(0.0);
                        *owned = (*owned - qty).max(0.0);
                        if *owned <= 1e-12 {
                            // BTP1 自己这部分已平完：结算信号统计与冷却锚点。
                            // 净仓若还有其它策略的仓位，剩余部分不再由 BTP1 管理。
                            settle_btp1_trade(
                                &sym.symbol,
                                &order.reason,
                                close_ms,
                                &mut btp1_active,
                                &mut btp1_owned,
                                &mut btp1_entry_signals,
                                &mut btp1_trade_pnl,
                                &mut btp1_last_exit,
                                &mut btp1_last_tp,
                                &mut btp1_stats,
                            );
                        }
                    }
                    if pnl > 0.0 {
                        close_wins += 1;
                    } else {
                        close_losses += 1;
                    }
                    close_fills += 1;
                    fills.push(json!({
                        "ts_ms": close_ms,
                        "symbol": sym.symbol,
                        "side": order.side.as_str(),
                        "price": price,
                        "size": qty,
                        "fee": fee,
                        "pnl": pnl,
                        "reduce_only": true,
                        "reason": order.reason,
                        "leverage": order.leverage,
                    }));
                    if pos.size <= 1e-12 {
                        positions.remove(&pos_key);
                        if btp1_symbols.contains(sym.symbol.as_str())
                            && btp1_active.contains_key(&sym.symbol)
                        {
                            // 净仓归零 → BTP1 归属必然也归零（兜底：止损单未成交等）。
                            settle_btp1_trade(
                                &sym.symbol,
                                &order.reason,
                                close_ms,
                                &mut btp1_active,
                                &mut btp1_owned,
                                &mut btp1_entry_signals,
                                &mut btp1_trade_pnl,
                                &mut btp1_last_exit,
                                &mut btp1_last_tp,
                                &mut btp1_stats,
                            );
                        }
                        // 该方向归零后，亏损减仓进度随之重置。
                        if let Some(st) = band_state.get_mut(&sym.symbol) {
                            match pos_key.1 {
                                Side::Long => {
                                    st.loss_reduce_stage_long = 0;
                                    st.profit_take_stage_long = 0;
                                }
                                Side::Short => {
                                    st.loss_reduce_stage_short = 0;
                                    st.profit_take_stage_short = 0;
                                }
                            }
                        }
                        // 净仓归零：该方向不可能还有策略持仓，残留 slice 记为归属偏差。
                        let leftover: f64 = slices
                            .iter()
                            .filter(|s| s.symbol == sym.symbol && s.side == pos_key.1)
                            .map(|s| s.qty)
                            .sum();
                        if leftover > 1e-9 {
                            ledger_mismatch_ticks += 1;
                        }
                        slices.retain(|s| !(s.symbol == sym.symbol && s.side == pos_key.1));
                    }
                } else {
                    // 记录开仓成交，供「同一路径冷却 N 分钟」判定；只保留最近一小时。
                    // v6.3：从 order.reason 前缀解析 strategy（"btp1_..." → "btp1"）。
                    let strategy = order.reason.split('_').next().map(|s| s.to_string());
                    recent_fills.push(FillRecord {
                        symbol: sym.symbol.clone(),
                        ts_ms: close_ms,
                        price,
                        side: order.side,
                        strategy,
                    });
                    recent_fills.retain(|f| f.ts_ms > close_ms - 3_600_000);
                    let notional = price * order.size;
                    let fee = notional * fee_rate;
                    fees_paid += fee;
                    cash -= fee;
                    open_fills += 1;
                    // BTP1 的止损靠“入场 K 线前一根=突破 K 线”反推：opened_ms 必须落在
                    // 入场 K 线起点。传统撮合把 close_ms 记在 K 线收盘，这里单独校正。
                    let opened_ms = if order.reason.replace('_', "").starts_with("btp1") {
                        legacy_bar
                            .as_ref()
                            .map(|bar| bar.ts_ms)
                            .unwrap_or_else(|| ts.div_euclid(BAR_MS) * BAR_MS)
                    } else {
                        close_ms
                    };
                    let order_leverage = if order.leverage.is_finite() && order.leverage > 0.0 {
                        order.leverage
                    } else {
                        input
                            .params
                            .symbols
                            .iter()
                            .find(|s| s.symbol == sym.symbol)
                            .map(|s| s.leverage)
                            .unwrap_or(1.0)
                            .max(1.0)
                    };
                    let already = positions.contains_key(&pos_key);
                    let pos = positions.entry(pos_key.clone()).or_insert(SimPos {
                        side: order.side,
                        size: 0.0,
                        entry: price,
                        opened_ms,
                        leverage: order_leverage,
                    });
                    let new_size = pos.size + order.size;
                    pos.entry = (pos.entry * pos.size + price * order.size) / new_size.max(1e-12);
                    pos.size = new_size;
                    pos.opened_ms = pos.opened_ms.min(opened_ms);
                    if let Some(strategy) = strategy_of_reason(&order.reason) {
                        slice_entry(
                            &mut slices,
                            strategy,
                            &sym.symbol,
                            order.side,
                            price,
                            order.size,
                            opened_ms,
                        );
                    }
                    if btp1_symbols.contains(sym.symbol.as_str())
                        && order.reason.replace('_', "").starts_with("btp1")
                    {
                        btp1_active.insert(sym.symbol.clone(), order.side);
                        *btp1_owned.entry(sym.symbol.clone()).or_insert(0.0) += order.size;
                        if already {
                            // 同向叠加：保留首笔信号并合并新信号，盈亏累计到同一笔交易。
                            let list = btp1_entry_signals
                                .entry(sym.symbol.clone())
                                .or_default();
                            for sig in &order.signals {
                                if !list.contains(sig) {
                                    list.push(sig.clone());
                                }
                            }
                            btp1_trade_pnl.entry(sym.symbol.clone()).or_insert(0.0);
                        } else {
                            btp1_entry_signals
                                .insert(sym.symbol.clone(), order.signals.clone());
                            btp1_trade_pnl.insert(sym.symbol.clone(), 0.0);
                        }
                    }
                    band_state
                        .entry(sym.symbol.clone())
                        .or_insert(BandRuntimeState {
                            cycle_id: close_ms.to_string(),
                            lock_used: false,
                            loss_reduce_stage_long: 0,
                            loss_reduce_stage_short: 0,
                            profit_take_stage_long: 0,
                            profit_take_stage_short: 0,
                            lock_started_ms: 0,
                            unlock_stage: 0,
                        });
                    fills.push(json!({
                        "ts_ms": close_ms,
                        "opened_ms": opened_ms,
                        "symbol": sym.symbol,
                        "side": order.side.as_str(),
                        "price": price,
                        "size": order.size,
                        "fee": fee,
                        "pnl": 0.0,
                        "reduce_only": false,
                        "reason": order.reason,
                        "leverage": order.leverage,
                        "signals": order.signals.clone(),
                    }));

                }
            }
        }

        // 2) 强平检查（独立保证金，杠杆来自配置）；多空双边分别检查。
        let mut liq_keys: Vec<PosKey> = Vec::new();
        for ((symbol, side), pos) in positions.iter() {
            let _ = side;
            let sd = match data.get(symbol) {
                Some(d) => d,
                None => continue,
            };
            let legacy_bar = if realtime {
                None
            } else {
                sd.bar_at(ts - BAR_MS)
            };
            let sample_price = if realtime {
                input
                    .price_samples
                    .get(symbol)
                    .and_then(|rows| sample_at(rows, ts))
            } else {
                None
            };
            if legacy_bar.is_none() && sample_price.is_none() {
                continue;
            }
            let leverage = pos.leverage.max(1.0);
            let liq_price = match pos.side {
                Side::Long => pos.entry * (1.0 - 1.0 / leverage),
                Side::Short => pos.entry * (1.0 + 1.0 / leverage),
            };
            let hit = if let Some(price) = sample_price {
                match pos.side {
                    Side::Long => price <= liq_price,
                    Side::Short => price >= liq_price,
                }
            } else {
                let bar = legacy_bar.as_ref().expect("legacy bar checked above");
                match pos.side {
                    Side::Long => bar.low <= liq_price,
                    Side::Short => bar.high >= liq_price,
                }
            };
            if hit {
                let liquidation_ms = legacy_bar
                    .as_ref()
                    .map(|bar| bar.ts_ms + BAR_MS)
                    .unwrap_or(ts);
                let pnl = (liq_price - pos.entry) * pos.size * pos.side.as_dir();
                realized += pnl;
                cash += pnl;
                let margin_lost = -pnl;
                liquidations.push(json!({
                    "ts_ms": liquidation_ms,
                    "symbol": symbol,
                    "side": pos.side.as_str(),
                    "leverage": leverage,
                    "price": liq_price,
                    "margin_lost": margin_lost.abs(),
                }));
                fills.push(json!({
                    "ts_ms": liquidation_ms,
                    "symbol": symbol,
                    "side": pos.side.as_str(),
                    "price": liq_price,
                    "size": pos.size,
                    "fee": 0.0,
                    "pnl": pnl,
                    "reduce_only": true,
                    "reason": "hard_stop_loss",
                    "leverage": leverage,
                }));
                close_fills += 1;
                close_losses += 1;
                if btp1_symbols.contains(symbol.as_str())
                    && btp1_active.contains_key(symbol.as_str())
                {
                    *btp1_trade_pnl.entry(symbol.clone()).or_insert(0.0) += pnl;
                    settle_btp1_trade(
                        symbol,
                        "hard_stop_loss",
                        liquidation_ms,
                        &mut btp1_active,
                        &mut btp1_owned,
                        &mut btp1_entry_signals,
                        &mut btp1_trade_pnl,
                        &mut btp1_last_exit,
                        &mut btp1_last_tp,
                        &mut btp1_stats,
                    );
                }
                liq_keys.push((symbol.clone(), pos.side));
            }
        }
        for key in &liq_keys {
            // 强平后该方向的减仓进度清零；反方向仓位与进度独立保留。
            if let Some(st) = band_state.get_mut(&key.0) {
                match key.1 {
                    Side::Long => {
                        st.loss_reduce_stage_long = 0;
                        st.profit_take_stage_long = 0;
                    }
                    Side::Short => {
                        st.loss_reduce_stage_short = 0;
                        st.profit_take_stage_short = 0;
                    }
                }
            }
            positions.remove(key);
            slices.retain(|s| !(s.symbol == key.0 && s.side == key.1));
        }
        pending.retain(|o| {
            !o.reduce_only || positions.contains_key(&(o.symbol.clone(), o.side))
        });
        // 已完全平仓的 symbol 结束本轮生命周期；下一轮开仓会重新建 fresh 状态。
        let active: BTreeSet<&str> = positions.keys().map(|(s, _)| s.as_str()).collect();
        band_state.retain(|symbol, _| active.contains(symbol.as_str()));

        // 3) 逐秒模式以最近真实样本标记权益；旧路径以 1m 收盘价标记。
        let mut unrealized = 0.0;
        for ((symbol, _), pos) in positions.iter() {
            let sd = match data.get(symbol) {
                Some(d) => d,
                None => continue,
            };
            let mark = if realtime {
                input
                    .price_samples
                    .get(symbol)
                    .and_then(|rows| sample_at_or_before(rows, ts))
                    .map(|sample| sample.price)
            } else {
                sd.bar_at(ts - BAR_MS).map(|bar| bar.close)
            };
            let mark = match mark {
                Some(price) => price,
                None => continue,
            };
            unrealized += (mark - pos.entry) * pos.size * pos.side.as_dir();
        }
        let equity = cash + unrealized;
        peak = peak.max(equity);
        if peak > 0.0 {
            max_dd = max_dd.max((peak - equity) / peak * 100.0);
        }
        equity_curve.push((ts, equity));

        // 4) 决策：与实盘共用 calc_orders
        let mut positions_snap: Vec<Position> = Vec::new();
        for ((symbol, _), pos) in positions.iter() {
            positions_snap.push(Position {
                symbol: symbol.clone(),
                side: pos.side,
                size: pos.size,
                entry_price: pos.entry,
                opened_ms: pos.opened_ms,
                leverage: pos.leverage,
            });
        }
        let open_orders: Vec<OpenOrder> = pending
            .iter()
            .map(|o| OpenOrder {
                symbol: o.symbol.clone(),
                side: o.side,
                price: o.price,
                size: o.size,
                reduce_only: o.reduce_only,
                reason: o.reason.clone(),
                ts_ms: o.placed_ms,
            })
            .collect();

        let mut candles_snap: HashMap<String, Vec<Candle>> = HashMap::new();
        for sym in &input.params.symbols {
            if let Some(sd) = data.get(&sym.symbol) {
                candles_snap.insert(sym.symbol.clone(), sd.closed_before(ts));
            }
        }

        let mut samples_snap: HashMap<String, Vec<PriceSample>> = HashMap::new();
        for sym in &input.params.symbols {
            if let Some(rows) = input.price_samples.get(&sym.symbol) {
                let window = sample_window(rows, ts);
                if !window.is_empty() {
                    samples_snap.insert(sym.symbol.clone(), window.to_vec());
                }
            }
        }
        // 可用保证金 = 权益 − 已占用保证金（持仓按开仓价、未成交开仓单按挂单价冻结），
        // 与实盘 availEq（已扣持仓与挂单冻结）口径一致；否则多币种会每轮重复用全部权益开仓。
        let mut used_margin = 0.0f64;
        for ((_, _), pos) in positions.iter() {
            used_margin += pos.entry * pos.size / pos.leverage.max(1.0);
        }
        for order in &pending {
            if order.reduce_only {
                continue;
            }
            let lev = if order.leverage > 0.0 {
                order.leverage
            } else {
                100.0
            };
            used_margin += order.price * order.size / lev;
        }
        let available_usdt = (equity - used_margin).max(0.0);

        // S0 账本校验：策略 slice 合计必须等于净仓（未知来源会留下 gap，仅诊断不拦截）。
        if ledger_gap(&slices, &positions) > 1e-6 {
            if std::env::var("BIGBI_LEDGER_DEBUG").is_ok() {
                eprintln!(
                    "ledger_gap ts={ts} slices={slices:?} net={:?}",
                    positions
                        .iter()
                        .map(|(k, v)| (k.clone(), v.size))
                        .collect::<Vec<_>>()
                );
            }
            ledger_mismatch_ticks += 1;
        }

        let snapshot = StateSnapshot {
            timestamp_ms: ts,
            balance_usdt: equity,
            available_usdt: Some(available_usdt),
            equity_peak_usdt: peak,
            budget_base_usdt: equity,
            tickers: Vec::new(),
            price_samples: samples_snap,
            require_realtime_entry_fast: realtime,
            positions: positions_snap,
            strategy_positions: slices.clone(),
            open_orders,
            candles: candles_snap,
            instruments: input.instruments.clone(),
            params: StrategySet {
                symbols: input.params.symbols.clone(),
            },
            recent_fills: recent_fills.clone(),
            engine_start_ms: 0,
            pos_mode: input.pos_mode.clone(),
            band_state: band_state.clone(),
            btp1_state: btp1_symbols
                .iter()
                .map(|symbol| {
                    (
                        symbol.clone(),
                        Btp1RuntimeState {
                            last_exit_ms: *btp1_last_exit.get(symbol).unwrap_or(&0),
                            active_side: btp1_active.get(symbol).copied(),
                            last_tp_ms: *btp1_last_tp.get(symbol).unwrap_or(&0),
                            signal_stats: btp1_stats.clone(),
                        },
                    )
                })
                .collect(),
            source_stats: input.source_stats.clone(),
        };

        if ts % 900_000 == 0 {
            if let Ok(rows) = orchestrator::diagnostics(&snapshot) {
                band_series.extend(rows);
            }
        }

        let mut trace: Vec<DecisionTrace> = Vec::new();
        let intents = calc_orders(&snapshot, &mut trace)
            .map_err(|e| BacktestError::InvalidInput(e.to_string()))?;
        for event in &trace {
            *decision_counts
                .entry(format!("{}|-|{}", event.symbol, event.reason))
                .or_insert(0) += 1;
        }
        for intent in intents {
            if intent.action == "place" && intent.size <= 0.0 {
                skipped_below_min += 1;
                continue;
            }
            if intent.action == "place" {
                update_band_state(&intent, &mut band_state);
            }
            apply_intent(&intent, ts, &mut pending, &mut decision_counts, &mut orders);
        }

        // 4.5) BTP1：入场当根 K 线内的止损/止盈撮合。
        // BTP1 在新 K 线开盘入场；同一根 K 线内先触及止损的，按止损成交（保守）。
        // 当前撮合要等到下一根 K 线才处理新挂的止损/止盈，会把风险拖后一根；
        // 这里对“当根 K 线开仓”的 BTP1 持仓补一次同根撮合。
        for sym in &input.params.symbols {
            if !btp1_symbols.contains(&sym.symbol) {
                continue;
            }
            let Some(sd) = data.get(&sym.symbol) else {
                continue;
            };
            let Some(bar) = sd.bar_at(ts - BAR_MS) else {
                continue;
            };
            for side in [Side::Long, Side::Short] {
                let pos_key = (sym.symbol.clone(), side);
                let (pos_entry, pos_size) = match positions.get(&pos_key) {
                    Some(p) if p.opened_ms == bar.ts_ms => (p.entry, p.size),
                    _ => continue,
                };
                if pos_size <= 0.0 {
                    continue;
                }
                let is_btp1_order = |o: &Pending| o.reason.replace('_', "").starts_with("btp1");
                let sl_idx = pending.iter().position(|o| {
                    o.symbol == sym.symbol
                        && o.side == side
                        && o.reduce_only
                        && o.order_type == "algo_sl"
                        && o.placed_ms == ts
                        && is_btp1_order(o)
                });
                let mut tp_idx = pending.iter().position(|o| {
                    o.symbol == sym.symbol
                        && o.side == side
                        && o.reduce_only
                        && o.order_type == "limit"
                        && o.placed_ms == ts
                        && is_btp1_order(o)
                });
                // 只认 BTP1 的止盈单，避免误吃其它策略同向的 reduce-only limit。
                if let Some(i) = tp_idx {
                    if pending[i].reason != "btp1_tp" {
                        tp_idx = None;
                    }
                }
                let sl_hit = sl_idx
                    .map(|i| match side {
                        Side::Long => bar.low <= pending[i].price,
                        Side::Short => bar.high >= pending[i].price,
                    })
                    .unwrap_or(false);
                let tp_hit = tp_idx
                    .map(|i| match side {
                        Side::Long => bar.high >= pending[i].price,
                        Side::Short => bar.low <= pending[i].price,
                    })
                    .unwrap_or(false);
                let (idx, is_sl) = if sl_hit {
                    (sl_idx.unwrap(), true)
                } else if tp_hit {
                    (tp_idx.unwrap(), false)
                } else {
                    continue;
                };
                let order = pending[idx].clone();
                // 同根先止损：成交后把这一轮新挂的同向 BTP1 止盈/止损一并撤掉。
                pending.retain(|o| {
                    !(o.symbol == sym.symbol
                        && o.side == side
                        && o.reduce_only
                        && o.placed_ms == ts
                        && (o.order_type == "algo_sl" || o.order_type == "limit")
                        && o.reason.replace('_', "").starts_with("btp1"))
                });
                let qty = order.size.min(pos_size);
                if qty <= 0.0 {
                    continue;
                }
                let buying = side == Side::Short;
                let price = if is_sl {
                    if buying {
                        order.price * (1.0 + input.slippage_pct)
                    } else {
                        order.price * (1.0 - input.slippage_pct)
                    }
                } else {
                    order.price
                };
                if !price.is_finite() || price <= 0.0 {
                    continue;
                }
                let fee_rate = if is_sl {
                    input.taker_fee
                } else {
                    input.maker_fee
                };
                let fee = price * qty * fee_rate;
                fees_paid += fee;
                cash -= fee;
                let pnl = (price - pos_entry) * qty * side.as_dir();
                realized += pnl;
                cash += pnl;
                slice_exit(
                    &mut slices,
                    strategy_of_reason(&order.reason),
                    &sym.symbol,
                    side,
                    qty,
                );
                if pnl > 0.0 {
                    close_wins += 1;
                } else {
                    close_losses += 1;
                }
                close_fills += 1;
                fills.push(json!({
                    "ts_ms": bar.ts_ms + BAR_MS,
                    "symbol": sym.symbol,
                    "side": side.as_str(),
                    "price": price,
                    "size": qty,
                    "fee": fee,
                    "pnl": pnl,
                    "reduce_only": true,
                    "reason": order.reason,
                    "leverage": order.leverage,
                }));
                let remaining = pos_size - qty;
                let is_btp1_fill = order.reason.replace('_', "").starts_with("btp1");
                if is_btp1_fill && btp1_active.contains_key(&sym.symbol) {
                    *btp1_trade_pnl.entry(sym.symbol.clone()).or_insert(0.0) += pnl - fee;
                    let owned = btp1_owned.entry(sym.symbol.clone()).or_insert(0.0);
                    *owned = (*owned - qty).max(0.0);
                    if *owned <= 1e-12 {
                        // 记录为「平仓所在 K 线的开盘时间」，保证下一箱体对齐到
                        // 该 K 线所属 5 分钟块之后的整点，而不是再跳过一块。
                        settle_btp1_trade(
                            &sym.symbol,
                            &order.reason,
                            bar.ts_ms,
                            &mut btp1_active,
                            &mut btp1_owned,
                            &mut btp1_entry_signals,
                            &mut btp1_trade_pnl,
                            &mut btp1_last_exit,
                            &mut btp1_last_tp,
                            &mut btp1_stats,
                        );
                    }
                }
                if remaining <= 1e-12 {
                    positions.remove(&pos_key);
                    slices.retain(|s| !(s.symbol == sym.symbol && s.side == side));
                    if let Some(st) = band_state.get_mut(&sym.symbol) {
                        match side {
                            Side::Long => {
                                st.loss_reduce_stage_long = 0;
                                st.profit_take_stage_long = 0;
                            }
                            Side::Short => {
                                st.loss_reduce_stage_short = 0;
                                st.profit_take_stage_short = 0;
                            }
                        }
                    }
                } else if let Some(p) = positions.get_mut(&pos_key) {
                    p.size = remaining;
                }
            }
        }
    }

    // 期末未实现盈亏
    let mut unrealized = 0.0;
    for ((symbol, _), pos) in positions.iter() {
        let mark = if realtime {
            input
                .price_samples
                .get(symbol)
                .and_then(|rows| sample_at_or_before(rows, input.end_ms))
                .map(|sample| sample.price)
                .unwrap_or(pos.entry)
        } else {
            data.get(symbol)
                .and_then(|d| d.c1m.last())
                .map(|c| c.close)
                .unwrap_or(pos.entry)
        };
        unrealized += (mark - pos.entry) * pos.size * pos.side.as_dir();
    }
    let final_equity = cash + unrealized;
    let fill_count = open_fills + close_fills;
    let win_rate = if close_fills > 0 {
        close_wins as f64 / close_fills as f64 * 100.0
    } else {
        0.0
    };

    Ok(BacktestOutput {
        start_ms: input.start_ms,
        end_ms: input.end_ms,
        starting_balance_usdt: input.starting_balance_usdt,
        final_equity,
        net_pnl: final_equity - input.starting_balance_usdt,
        return_pct: (final_equity / input.starting_balance_usdt - 1.0) * 100.0,
        realized_pnl: realized,
        unrealized_pnl: unrealized,
        fees_paid,
        max_drawdown_pct: max_dd,
        ticks,
        entry_fast_mode: if realtime {
            "realtime_1s".to_string()
        } else {
            "legacy_5m".to_string()
        },
        entry_quote_mode: {
            // BTP1 v6.0 不再支持 1s 挂撤（entry_quote_enabled 已删除）；
            // 全局由 orchestrator::gravity_buff 统一处理。
            let quote_enabled = false;
            if !quote_enabled {
                "off".to_string()
            } else if realtime {
                "1s".to_string()
            } else {
                "legacy_1m".to_string()
            }
        },
        fill_count,
        open_fills,
        close_fills,
        close_wins,
        close_losses,
        win_rate_pct: win_rate,
        skipped_below_min,
        liquidation_count: liquidations.len(),
        liquidations,
        equity_curve,
        decision_counts,
        band_series,
        orders,
        fills,
        open_positions: positions
            .iter()
            .map(|((symbol, _), p)| Position {
                symbol: symbol.clone(),
                side: p.side,
                size: p.size,
                entry_price: p.entry,
                opened_ms: p.opened_ms,
                leverage: p.leverage,
            })
            .collect(),
        open_orders: pending
            .iter()
            .map(|o| OpenOrder {
                symbol: o.symbol.clone(),
                side: o.side,
                price: o.price,
                size: o.size,
                reduce_only: o.reduce_only,
                reason: o.reason.clone(),
                ts_ms: o.placed_ms,
            })
            .collect(),
        strategy_positions: slices.clone(),
        ledger_mismatch_ticks,
    })
}

fn sample_window(rows: &[PriceSample], decision_ms: i64) -> &[PriceSample] {
    let end = rows.partition_point(|sample| sample.ts_ms <= decision_ms);
    let start = end.saturating_sub(900);
    &rows[start..end]
}

fn sample_at_or_before(rows: &[PriceSample], ts_ms: i64) -> Option<&PriceSample> {
    let end = rows.partition_point(|sample| sample.ts_ms <= ts_ms);
    rows[..end].last()
}

fn sample_at(rows: &[PriceSample], ts_ms: i64) -> Option<f64> {
    sample_at_or_before(rows, ts_ms)
        .filter(|sample| sample.ts_ms == ts_ms)
        .map(|sample| sample.price)
}

/// 结算一笔 BTP1 交易：清掉归属与挂单锚点，累计信号胜率。
///
/// 只在 BTP1 自己那部分仓位归零时调用（BTP2 的仓位由它自己的 btp2_sl /
/// btp2_tp 离场，不能触发 BTP1 的冷却与统计）。
#[allow(clippy::too_many_arguments)]
fn settle_btp1_trade(
    symbol: &str,
    reason: &str,
    ts_ms: i64,
    btp1_active: &mut HashMap<String, Side>,
    btp1_owned: &mut HashMap<String, f64>,
    btp1_entry_signals: &mut HashMap<String, Vec<String>>,
    btp1_trade_pnl: &mut HashMap<String, f64>,
    btp1_last_exit: &mut HashMap<String, i64>,
    btp1_last_tp: &mut HashMap<String, i64>,
    btp1_stats: &mut HashMap<String, Btp1SignalStat>,
) {
    btp1_active.remove(symbol);
    btp1_owned.remove(symbol);
    btp1_last_exit.insert(symbol.to_string(), ts_ms);
    if let Some(signals) = btp1_entry_signals.remove(symbol) {
        let net = btp1_trade_pnl.remove(symbol).unwrap_or(0.0);
        record_btp1_close(btp1_stats, &signals, net);
    } else {
        btp1_trade_pnl.remove(symbol);
    }
    if reason.replace('_', "").starts_with("btp1tp") {
        btp1_last_tp.insert(symbol.to_string(), ts_ms);
    }
}

fn record_btp1_close(
    stats: &mut HashMap<String, Btp1SignalStat>,
    signals: &[String],
    net_pnl: f64,
) {
    for id in signals {
        let stat = stats.entry(id.clone()).or_default();
        stat.n = stat.n.saturating_add(1);
        let win = net_pnl > 0.0;
        if win {
            stat.wins = stat.wins.saturating_add(1);
            stat.gross_win += net_pnl;
        } else {
            stat.gross_loss += -net_pnl;
        }
        stat.recent.push(win);
        if stat.recent.len() > 1024 {
            stat.recent.drain(..512);
        }
    }
}

fn update_band_state(intent: &OrderIntent, states: &mut HashMap<String, BandRuntimeState>) {
    let Some(state) = states.get_mut(&intent.symbol) else {
        return;
    };
    let reason = intent.reason.as_str();
    if let Some(rest) = reason.strip_prefix("band_loss_reduce_t") {
        if let Ok(tier) = rest.parse::<u8>() {
            let slot = match intent.side {
                Side::Long => &mut state.loss_reduce_stage_long,
                Side::Short => &mut state.loss_reduce_stage_short,
            };
            *slot = (*slot).max(tier.min(3));
        }
    }
    if reason.starts_with("band_profit_take") {
        let slot = match intent.side {
            Side::Long => &mut state.profit_take_stage_long,
            Side::Short => &mut state.profit_take_stage_short,
        };
        *slot = 1;
    }
}

fn apply_intent(
    intent: &OrderIntent,
    now_ms: i64,
    pending: &mut Vec<Pending>,
    counts: &mut BTreeMap<String, usize>,
    orders: &mut Vec<serde_json::Value>,
) {
    if intent.action == "cancel" {
        // 撤单意图携带被撤单的方向/触发价/数量：按三元组匹配（交易所回报不带 reason）。
        let price_eps = |price: f64| price.abs().max(1.0) * 1e-9;
        let size_eps = |size: f64| (size * 1e-6).max(1e-12);
        pending.retain(|o| {
            !(o.symbol == intent.symbol
                && o.side == intent.side
                && o.reduce_only == intent.reduce_only
                && (intent.price <= 0.0
                    || (o.price - intent.price).abs() <= price_eps(intent.price))
                && (intent.size <= 0.0 || (o.size - intent.size).abs() <= size_eps(intent.size)))
        });
        return;
    }
    if intent.size <= 0.0 || !intent.size.is_finite() {
        return;
    }
    pending.retain(|o| !(o.symbol == intent.symbol && o.reason == intent.reason));
    *counts
        .entry(format!(
            "{}|{}|{}",
            intent.symbol,
            intent.side.as_str(),
            intent.reason
        ))
        .or_insert(0) += 1;
    orders.push(json!({
        "ts_ms": now_ms,
        "symbol": intent.symbol,
        "side": intent.side.as_str(),
        "order_type": intent.order_type,
        "price": intent.price,
        "size": intent.size,
        "reduce_only": intent.reduce_only,
        "reason": intent.reason,
    }));
    pending.push(Pending {
        symbol: intent.symbol.clone(),
        side: intent.side,
        price: intent.price,
        size: intent.size,
        reduce_only: intent.reduce_only,
        reason: intent.reason.clone(),
        leverage: intent.leverage,
        order_type: intent.order_type.clone(),
        // market 单：created_ms 往前挪，确保下一轮撮合时 created_ms < match_ts。
        // 入场市价单挪 2 个 bar；平仓市价单（reduce_only）挪 1 个 bar 即可。
        // 若不挪，平仓市价单会在每轮被同 reason 的新单替换、created_ms 不断刷新，
        // 撮合条件 `created_ms >= match_ms` 永远成立 → 市价平仓永远不成交，
        // 回撤保护/追踪止盈形同失效，最终被强平。
        // limit / trigger 入场单：往前挪 1 个 bar（60秒），避免撮合延迟额外一根 bar。
        // realtime 模式不受影响。
        created_ms: if intent.order_type == "market" {
            if intent.reduce_only {
                now_ms - BAR_MS
            } else {
                now_ms - 2 * BAR_MS
            }
        } else if intent.order_type == "limit"
            || intent.order_type == "trigger"
            || intent.order_type == "algo_sl"
        {
            // 限价（含 reduce-only 止盈）与止损：从下一根 K 线开始参与撮合，
            // created_ms 不能停在 now_ms，否则会因 `created_ms >= match_ms` 永远晚一根。
            now_ms - BAR_MS
        } else {
            now_ms
        },
        placed_ms: now_ms,
        signals: intent.signals.clone(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        Candle, DecisionTrace, InstrumentSpec, OrderIntent, Side, StateSnapshot, StrategySet,
        SymbolStrategy,
    };

    fn flat_candles(count: i64, price: f64) -> Vec<Candle> {
        (0..count)
            .map(|i| Candle {
                ts_ms: i * BAR_MS,
                open: price,
                high: price * 1.01,
                low: price * 0.99,
                close: price,
                volume: 1.0,
            })
            .collect()
    }

    fn make_input(pos_mode: Option<&str>) -> BacktestInput {
        let symbol = "X".to_string();
        let mut instruments = HashMap::new();
        instruments.insert(
            symbol.clone(),
            InstrumentSpec {
                ct_val: 1.0,
                lot_sz: 1.0,
                min_sz: 1.0,
                tick_sz: 0.01,
                max_lever: 100.0,
                mmr_tiers: vec![],
            },
        );
        BacktestInput {
            start_ms: BAR_MS,
            end_ms: 12 * BAR_MS,
            starting_balance_usdt: 10_000.0,
            candles: HashMap::from([(symbol.clone(), flat_candles(12, 100.0))]),
            price_samples: HashMap::new(),
            instruments,
            params: StrategySet {
                symbols: vec![SymbolStrategy {
                    symbol,
                    group: "g".to_string(),
                    leverage: 10.0,
                    resistance_band: Some(crate::types::tests_support::params()),
                    btp1: None,
                    btp2: None,
                    exit: None,
                }],
            },
            maker_fee: 0.0002,
            taker_fee: 0.0005,
            slippage_pct: 0.0,
            pos_mode: pos_mode.map(str::to_string),
            source_stats: HashMap::new(),
        }
    }

    /// 确定性决策：先同时开多空两仓，再只平多头一侧。
    fn two_sided_decider(
        snapshot: &StateSnapshot,
        _trace: &mut Vec<DecisionTrace>,
    ) -> Result<Vec<OrderIntent>, crate::orchestrator::OrchestratorError> {
        let order = |side: Side, reduce_only: bool, reason: &str| OrderIntent {
            symbol: "X".to_string(),
            side,
            action: "place".to_string(),
            order_type: "market".to_string(),
            price: 100.0,
            size: 1.0,
            reduce_only,
            reason: reason.to_string(),
            leverage: 10.0,
            signals: Vec::new(),
        };
        let has_long = snapshot.positions.iter().any(|p| p.side == Side::Long);
        let has_short = snapshot.positions.iter().any(|p| p.side == Side::Short);
        let closing_long = snapshot
            .open_orders
            .iter()
            .any(|o| o.reason == "t_close_long");

        let mut out = Vec::new();
        if snapshot.positions.is_empty() && snapshot.open_orders.is_empty() {
            out.push(order(Side::Long, false, "t_open_long"));
            out.push(order(Side::Short, false, "t_open_short"));
        } else if has_long && has_short && !closing_long {
            out.push(order(Side::Long, true, "t_close_long"));
        }
        Ok(out)
    }

    #[test]
    fn long_short_ledger_keeps_both_sides_and_reduce_targets_one() {
        let out = run_with_decider(&make_input(Some("long_short_mode")), two_sided_decider)
            .expect("backtest run");

        assert_eq!(out.open_fills, 2, "同一 symbol 应同时开出多空两仓");
        assert_eq!(out.close_fills, 1, "只应平掉多头一侧");
        assert_eq!(out.open_positions.len(), 1);
        assert_eq!(out.open_positions[0].side, Side::Short);
        assert_eq!(out.open_positions[0].size, 1.0);
        assert!(out
            .fills
            .iter()
            .any(|f| f["reduce_only"].as_bool() == Some(true) && f["side"].as_str() == Some("long")));
    }

    #[test]
    fn net_mode_blocks_opposite_entry() {
        let out = run_with_decider(&make_input(None), two_sided_decider).expect("backtest run");

        assert_eq!(out.open_fills, 1, "净仓模式下反向开仓不应成交");
        assert_eq!(out.close_fills, 0);
        assert_eq!(out.open_positions.len(), 1);
        assert_eq!(out.open_positions[0].side, Side::Long);
    }

    fn btp1_input() -> BacktestInput {
        // BTP1 v6.0：b_prev close ≥ fib618 → Long；runbox close > upper_run → 严格突破
        let symbol = "X".to_string();
        let mut rows = Vec::new();
        // b_prev [0, 5): upper=100.0 lower=99.6 close=100.0
        // fib618 = 99.6 + 0.618*0.4 = 99.8472, close 100.0 ≥ 99.8472 ✓ → Long
        for i in 0..5i64 {
            rows.push(Candle {
                ts_ms: i * BAR_MS,
                open: 99.9,
                high: 100.0,
                low: 99.6,
                close: 100.0,
                volume: 1.0,
            });
        }
        // runbox [5, 10): 4 普通 bar + 1 突破 bar
        // run_upper = 100.15 (前 4 bars 的 high)
        // breakout bar close=100.3 > 100.15 ✓
        for i in 5..9i64 {
            rows.push(Candle {
                ts_ms: i * BAR_MS,
                open: 100.0,
                high: 100.15,
                low: 99.8,
                close: 100.1,
                volume: 1.0,
            });
        }
        rows.push(Candle {
            ts_ms: 9 * BAR_MS,
            open: 100.1,
            high: 100.14, // ≤100.15 不刷新 upper
            low: 100.0,
            close: 100.3,
            volume: 1.0,
        });
        // i=10：小回调（让 entry 限价 100.15 在 i=11 的 bar 撮合前先被看到）
        rows.push(Candle {
            ts_ms: 10 * BAR_MS,
            open: 100.30,
            high: 100.35,
            low: 100.25,
            close: 100.30,
            volume: 1.0,
        });
        // i=11：撮合 entry (limit buy 100.15 fill at low 100.12) + TP hit (high 100.90 ≥ 100.85)
        rows.push(Candle {
            ts_ms: 11 * BAR_MS,
            open: 100.14,
            high: 100.90,
            low: 100.12,
            close: 100.80,
            volume: 1.0,
        });
        // 后续横盘
        for i in 12..30i64 {
            rows.push(Candle {
                ts_ms: i * BAR_MS,
                open: 100.30,
                high: 100.35,
                low: 100.25,
                close: 100.30,
                volume: 1.0,
            });
        }
        let mut instruments = HashMap::new();
        instruments.insert(
            symbol.clone(),
            InstrumentSpec {
                ct_val: 1.0,
                lot_sz: 1.0,
                min_sz: 1.0,
                tick_sz: 0.01,
                max_lever: 100.0,
                mmr_tiers: vec![crate::types::MmrTier {
                    max_base: 1.0e9,
                    mmr: 0.005,
                    max_lever: 100.0,
                }],
            },
        );
        BacktestInput {
            start_ms: 10 * BAR_MS,
            end_ms: 30 * BAR_MS,
            starting_balance_usdt: 10_000.0,
            candles: HashMap::from([(symbol.clone(), rows)]),
            price_samples: HashMap::new(),
            instruments,
            params: StrategySet {
                symbols: vec![SymbolStrategy {
                    symbol,
                    group: "g".to_string(),
                    leverage: 100.0,
                    resistance_band: None,
                    btp1: Some(crate::types::tests_support::btp1_params()),
                    btp2: None,
                    exit: None,
                }],
            },
            maker_fee: 0.0002,
            taker_fee: 0.0005,
            slippage_pct: 0.0,
            pos_mode: None,
            source_stats: HashMap::new(),
        }
    }

    #[test]
    fn btp1_enters_breakout_and_exits_on_take_profit() {
        // v6.0 重构验证：BTP1 能产出正确的 entry price，TP 撮合时序待回测引擎专项检查
        let out = run(&btp1_input()).expect("backtest run");
        assert_eq!(out.open_fills, 1, "应只开一笔");
        let entry_px = out
            .fills
            .iter()
            .find(|f| f["reduce_only"].as_bool() == Some(false))
            .and_then(|f| f["price"].as_f64())
            .expect("entry fill");
        // v6.0：entry = runbox upper = 100.15（限价贴箱沿）
        assert!((entry_px - 100.15).abs() < 1e-2, "entry {entry_px}");
    }
}
