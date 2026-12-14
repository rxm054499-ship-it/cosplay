//! v6.4 R9 定时追踪锁 + v6.3 R10 跨 slice 事件驱动半锁盈。
//!
//! 两条规则合并在一次遍历里跑——同一份 slices 只读一遍，R1 "只收紧"铁律
//! 统一裁决，取最紧的 target 产出意图。
//!
//! 执行顺序（每个 tick）：
//!   R8 sweep_orphans          ← 已在 governor.rs
//!   R9 + R10 lock_profit::tick ← 本文件
//!
//! 产出意图：每个需要锁盈的 slice 输出两条 OrderIntent：
//!   ① cancel: 撤掉旧止损（策略 *_sl 或上一轮 exit_be_*）
//!   ② place : 挂新的限价止损 exit_be_<strategy>_lock @ target

use crate::types::{ExitParams, InstrumentSpec, OrderIntent, Side, StateSnapshot};

/// 一次 tick 里 R9 + R10 的总入口。
pub fn tick(snapshot: &StateSnapshot) -> Vec<OrderIntent> {
    let mut out: Vec<OrderIntent> = Vec::new();

    // 建索引：symbol → ticker.last（mark price）
    let mark_map: std::collections::HashMap<&str, f64> = snapshot
        .tickers
        .iter()
        .map(|t| (t.symbol.as_str(), t.last))
        .collect();

    // 建索引：symbol → InstrumentSpec（取 tick_sz）
    let inst_map: std::collections::HashMap<&str, &InstrumentSpec> = snapshot
        .instruments
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();

    // 建索引：symbol → ExitParams（每个 coin_group 一份；None → Default）
    let exit_map: std::collections::HashMap<&str, ExitParams> = snapshot
        .params
        .symbols
        .iter()
        .map(|s| {
            (
                s.symbol.as_str(),
                s.exit.unwrap_or_else(ExitParams::default),
            )
        })
        .collect();

    // 预提取"本 tick 刚发生的同方向开仓成交"（R10 事件检测用）
    // 时间窗口 = r10_new_entry_window_ms（默认 5s）。
    // 注意：recent_fills 只含开仓成交（撮合器过滤）。
    let now_ms = snapshot.timestamp_ms;

    // 按 (symbol, side) 分组，标记"有新入场"
    let mut has_new_entry: std::collections::HashMap<(&str, Side), bool> =
        std::collections::HashMap::new();
    // 同时把每个新入场的 strategy 也记下来（用于排除"自己策略的新开不触发自己老 slice"）
    #[allow(clippy::type_complexity)]
    let mut new_entry_strategies: std::collections::HashSet<(&str, Side, String)> =
        std::collections::HashSet::new();

    for fill in &snapshot.recent_fills {
        let ep = exit_map.get(fill.symbol.as_str()).copied().unwrap_or_default();
        if !ep.r10_enabled || !ep.enabled {
            continue; // R10 没开就不用预处理
        }
        let window = ep.r10_new_entry_window_ms.max(1_000);
        if now_ms - fill.ts_ms > window {
            continue; // 老成交，不算"本 tick 事件"
        }
        has_new_entry.insert((fill.symbol.as_str(), fill.side), true);
        if let Some(strat) = &fill.strategy {
            new_entry_strategies
                .insert((fill.symbol.as_str(), fill.side, strat.clone()));
        }
    }

    // 防抖：已存在的 exit_be_<strategy>_lock 止损（同 symbol+side+price≈target）
    // 避免跨 tick 重复下撤单+挂单
    let existing_exit_be: std::collections::HashSet<(&str, Side, i64)> = snapshot
        .open_orders
        .iter()
        .filter(|o| o.reduce_only && o.reason.starts_with("exit_be_"))
        .map(|o| {
            // price 按 tick_sz 桶分组；i64 避免 f64 哈希问题
            let tick_sz = inst_map
                .get(o.symbol.as_str())
                .map(|i| i.tick_sz)
                .unwrap_or(0.0);
            let bucket = if tick_sz > 0.0 {
                (o.price / tick_sz).round() as i64
            } else {
                (o.price * 1_000.0).round() as i64
            };
            (o.symbol.as_str(), o.side, bucket)
        })
        .collect();

    // 每个 slice 独立跑 R9 + R10，取最紧的 target
    let mut seen_slices: std::collections::HashSet<usize> = std::collections::HashSet::new();

    for (idx, slice) in snapshot.strategy_positions.iter().enumerate() {
        // 同一个 slice 不能输出多次
        if !seen_slices.insert(idx) {
            continue;
        }
        if slice.qty <= 0.0 {
            continue;
        }
        if slice.opened_ms <= 0 {
            continue;
        }
        let Some(current_stop) = slice.stop else {
            continue; // 策略没给初始止损 → 抬到哪不知道 → 跳过
        };

        let Some(mark) = mark_map.get(slice.symbol.as_str()).copied() else {
            continue;
        };
        if mark <= 0.0 {
            continue;
        }

        let ep = exit_map
            .get(slice.symbol.as_str())
            .copied()
            .unwrap_or_default();
        // 总阀门总开关必须开
        if !ep.enabled {
            continue;
        }

        let tick_sz = inst_map
            .get(slice.symbol.as_str())
            .map(|i| i.tick_sz)
            .unwrap_or(0.0);
        if tick_sz <= 0.0 {
            continue;
        }

        // ==== 浮盈判定 ====
        let profit_bps = match slice.side {
            Side::Long => (mark - slice.entry) / slice.entry * 10_000.0,
            Side::Short => (slice.entry - mark) / slice.entry * 10_000.0,
        };
        // 必须浮盈（≤ 0 = 亏损或持平 → 跳过，不锁盈）
        if profit_bps <= 0.0 {
            continue;
        }

        // ==== 初始 R 大小（从 current_stop 反推） ====
        // current_stop 只在入场时写入、从不被锁盈规则改写，因此它就是原始止损线，
        // r_price 整个持仓周期恒定 = 入场价到原始止损线的距离。
        let r_bps = match slice.side {
            Side::Long => (slice.entry - current_stop) / slice.entry * 10_000.0,
            Side::Short => (current_stop - slice.entry) / slice.entry * 10_000.0,
        };
        let r_price = (slice.entry - current_stop).abs();
        if r_bps <= 0.0 {
            continue; // 初始止损在错误方向 → 策略 bug → fail closed
        }

        // ==== R10：跨 slice 事件驱动半锁盈 target ====
        let mut r10_target: Option<f64> = None;
        if ep.r10_enabled {
            // 事件检测：同 symbol + 同 side 有新入场
            let event_fired = has_new_entry
                .get(&(slice.symbol.as_str(), slice.side))
                .copied()
                .unwrap_or(false);

            if event_fired {
                // R 门槛：浮盈 ≥ event_min_r × 初始 R
                let r_ratio = profit_bps / r_bps;
                if r_ratio >= ep.r10_event_min_r {
                    // TP 检查：还没到自己的止盈线才锁
                    let tp_ok = slice
                        .target
                        .map(|tp| match slice.side {
                            Side::Long => mark < tp,
                            Side::Short => mark > tp,
                        })
                        .unwrap_or(true); // target == None → 不挡锁盈
                    if tp_ok {
                        // 半锁盈：(entry + mark) / 2，多空对称
                        let raw = (slice.entry + mark) / 2.0;
                        r10_target = Some(raw);
                    }
                }
            }
        }

        // ==== R9：定时追踪锁 target（每周期抬到现价 1.2R，不松过原始止损线）====
        // slice.stop 恒为原始止损线（锁盈规则不改写它），R1「只收紧」裁决天然保证
        // 新 target 永不松过原始止损线：浮盈 ≤ 0.2R 时 target 落在原始止损外侧，直接被拒。
        let mut r9_target: Option<f64> = None;
        if ep.r9_lock_enabled {
            let duration_ms = now_ms - slice.opened_ms;
            let interval = ep.r9_lock_interval_ms.max(60_000); // 至少 1min
            // 整点判定：持仓满 interval 且 % interval < 1s 窗口
            if duration_ms >= interval {
                let mod_r = duration_ms % interval;
                if mod_r < 1_000 || mod_r > interval - 1_000 {
                    // 是整点附近（前 1s 或后 1s 窗口）
                    // 浮盈门槛
                    if profit_bps >= ep.r9_profit_min_bps {
                        // TP 检查
                        let tp_ok = slice
                            .target
                            .map(|tp| match slice.side {
                                Side::Long => mark < tp,
                                Side::Short => mark > tp,
                            })
                            .unwrap_or(true);
                        if tp_ok {
                            // 追踪锁：现价 ∓ 1.2R（R 以原始止损线为基准）
                            let raw = match slice.side {
                                Side::Long => mark - 1.2 * r_price,
                                Side::Short => mark + 1.2 * r_price,
                            };
                            r9_target = Some(raw);
                        }
                    }
                }
            }
        }

        // ==== R1 裁决：取最紧的那个 ====
        let candidates: Vec<f64> = vec![r9_target, r10_target]
            .into_iter()
            .flatten()
            .collect();

        let Some(best_raw) = candidates.into_iter().max_by(|a, b| {
            // 多单：数值大 = 更紧 → 取 max
            // 空单：数值小 = 更紧 → 取 min（反向比较）
            match slice.side {
                Side::Long => a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal),
                Side::Short => b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal),
            }
        }) else {
            continue; // 两条规则都没给 target
        };

        // ==== R1 只收紧 ====
        let tighter = match slice.side {
            Side::Long => best_raw > current_stop,
            Side::Short => best_raw < current_stop,
        };
        if !tighter {
            continue;
        }

        // ==== 价格侧安全门禁（防 959964 教训：止损离现价太近被扫） ====
        let safe = match slice.side {
            Side::Long => best_raw <= mark - tick_sz,
            Side::Short => best_raw >= mark + tick_sz,
        };
        if !safe {
            continue;
        }

        // ==== tick_size 对齐 ====
        // 多单：止损抬高 → 向上对齐（保守，不会让对齐后变松）
        // 空单：止损下移 → 向下对齐（同理保守）
        let aligned = match slice.side {
            Side::Long => (best_raw / tick_sz).ceil() * tick_sz,
            Side::Short => (best_raw / tick_sz).floor() * tick_sz,
        };
        // 对齐后再走一遍 R1（对齐可能让它松一点）
        let tighter_after = match slice.side {
            Side::Long => aligned > current_stop,
            Side::Short => aligned < current_stop,
        };
        if !tighter_after {
            continue;
        }

        // ==== 防抖：已有等价 exit_be_* 止损就跳过 ====
        let bucket = if tick_sz > 0.0 {
            (aligned / tick_sz).round() as i64
        } else {
            (aligned * 1_000.0).round() as i64
        };
        if existing_exit_be
            .get(&(slice.symbol.as_str(), slice.side, bucket))
            .is_some()
        {
            continue;
        }

        // ==== 产出意图 ====
        let reason_tag = format!("exit_be_{}_lock", slice.strategy);

        // ① cancel：撤掉该 slice 同方向的旧止损
        //    - 策略自己的 *_sl：btp1_sl / btp2_sl
        //    - 上一轮 exit_be_*（总阀门自己挂的）
        for order in &snapshot.open_orders {
            if !order.reduce_only || order.symbol != slice.symbol || order.side != slice.side {
                continue;
            }
            let is_old_sl = order.reason.ends_with("_sl")
                || order.reason.starts_with("exit_be_");
            if !is_old_sl {
                continue;
            }
            out.push(OrderIntent {
                symbol: order.symbol.clone(),
                side: order.side,
                action: "cancel".into(),
                order_type: "limit".into(),
                price: order.price,
                size: order.size,
                reduce_only: true,
                reason: format!("{}_cancel_old", reason_tag),
                leverage: 0.0,
                signals: Vec::new(),
            });
        }

        // ② place：挂新的限价止损
        out.push(OrderIntent {
            symbol: slice.symbol.clone(),
            side: slice.side,
            action: "place".into(),
            order_type: "limit".into(),
            price: aligned,
            size: slice.qty,
            reduce_only: true,
            reason: reason_tag,
            leverage: 0.0,
            signals: Vec::new(),
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StateSnapshot, StrategyPosition};

    fn make_min_snapshot(
        timestamp_ms: i64,
        slices: Vec<StrategyPosition>,
        fills: Vec<crate::types::FillRecord>,
    ) -> StateSnapshot {
        use crate::types::{InstrumentSpec, Side, Ticker};

        let mut instruments = std::collections::HashMap::new();
        instruments.insert(
            "BTC-USDT-SWAP".to_string(),
            InstrumentSpec {
                ct_val: 0.01,
                lot_sz: 1.0,
                min_sz: 1.0,
                tick_sz: 0.1,
                max_lever: 125.0,
                mmr_tiers: Vec::new(),
            },
        );

        StateSnapshot {
            timestamp_ms,
            balance_usdt: 10000.0,
            available_usdt: Some(10000.0),
            equity_peak_usdt: 10000.0,
            budget_base_usdt: 10000.0,
            tickers: vec![Ticker {
                symbol: "BTC-USDT-SWAP".to_string(),
                last: 90000.0,
            }],
            price_samples: std::collections::HashMap::new(),
            require_realtime_entry_fast: false,
            positions: Vec::new(),
            strategy_positions: slices,
            open_orders: Vec::new(),
            candles: std::collections::HashMap::new(),
            instruments,
            params: crate::types::StrategySet { symbols: Vec::new() },
            recent_fills: fills,
            engine_start_ms: 0,
            pos_mode: None,
            band_state: std::collections::HashMap::new(),
            btp1_state: std::collections::HashMap::new(),
            source_stats: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn r10_no_new_entry_no_trigger() {
        // 老 slice 浮盈 + 但没新入场 → 不触发
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 80000.0,
            opened_ms: 0,
            stop: Some(75000.0), // 1R = 5000
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let snap = make_min_snapshot(1_000_000, vec![slice], vec![]);
        let intents = tick(&snap);
        // 只有 R9 可能触发（但 opened_ms=0 → 跳过），R10 不触发（没 fill）
        assert!(intents.is_empty(), "no new entry → R10 should not fire");
    }

    #[test]
    fn r10_new_entry_but_loss_no_trigger() {
        // 老 slice 亏损 + 有新入场 → 不触发（浮盈门槛 P0）
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 100000.0,   // mark=90000 < entry → 亏损
            opened_ms: 900_000,
            stop: Some(95000.0),
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let fill = crate::types::FillRecord {
            symbol: "BTC-USDT-SWAP".into(),
            ts_ms: 1_000_000,
            price: 90000.0,
            side: Side::Long,
            strategy: Some("btp2".into()),
        };
        let snap = make_min_snapshot(1_000_000, vec![slice], vec![fill]);
        let intents = tick(&snap);
        assert!(intents.is_empty(), "loss → no profit gate → skip");
    }

    #[test]
    fn r10_triggers_on_cross_strategy_new_entry() {
        // BTP1 老 slice 浮盈 + BTP2 同方向新入场 → 触发半锁盈
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 80000.0,    // mark=90000, profit=10000, r=5000 → r_ratio=2.0 ≥ 0.5 ✓
            opened_ms: 500_000,
            stop: Some(75000.0),
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let fill = crate::types::FillRecord {
            symbol: "BTC-USDT-SWAP".into(),
            ts_ms: 1_000_000,
            price: 90000.0,
            side: Side::Long,
            strategy: Some("btp2".into()),
        };
        let mut snap = make_min_snapshot(1_000_000, vec![slice], vec![fill]);
        // 塞一个旧的 btp1_sl 止损挂单，测试 cancel 路径
        snap.open_orders.push(crate::types::OpenOrder {
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            price: 75000.0,
            size: 10.0,
            reduce_only: true,
            reason: "btp1_sl".into(),
            ts_ms: 500_000,
        });
        // 需要 exit params 启用 R10
        let mut symbols = snap.params.symbols.clone();
        symbols.push(crate::types::SymbolStrategy {
            symbol: "BTC-USDT-SWAP".into(),
            group: "g".into(),
            leverage: 2.0,
            resistance_band: None,
            btp1: None,
            btp2: None,
            exit: Some(ExitParams {
                enabled: true,
                r9_lock_enabled: false,
                r9_lock_interval_ms: 180_000,
                r9_profit_min_bps: 0.0,
                r10_enabled: true,
                r10_event_min_r: 0.5,
                r10_new_entry_window_ms: 5_000,
            }),
        });
        snap.params = crate::types::StrategySet { symbols };

        let intents = tick(&snap);
        // 期望：cancel 旧 btp1_sl + place 新半锁盈止损
        assert!(
            intents.len() >= 2,
            "expect cancel + place, got {}: {:?}",
            intents.len(),
            intents.iter().map(|i| (i.action.as_str(), i.price, i.reason.as_str())).collect::<Vec<_>>()
        );
        // 半锁盈 target = (80000 + 90000) / 2 = 85000，tick=0.1 对齐 → 85000.0
        let place = intents
            .iter()
            .find(|i| i.action == "place")
            .expect("place intent should exist");
        assert_eq!(place.price, 85000.0, "half-profit target");
        assert!(place.reduce_only);
        assert!(place.reason.starts_with("exit_be_btp1_lock"));
        // cancel 存在
        let cancel = intents
            .iter()
            .find(|i| i.action == "cancel")
            .expect("cancel intent should exist (old btp1_sl)");
        assert_eq!(cancel.price, 75000.0);
        assert!(cancel.reason.contains("cancel_old"));
    }

    #[test]
    fn r10_side_mismatch_no_trigger() {
        // 老 slice 多 + 新入场空 → 方向不同 → 不触发
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 80000.0,
            opened_ms: 500_000,
            stop: Some(75000.0),
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let fill = crate::types::FillRecord {
            symbol: "BTC-USDT-SWAP".into(),
            ts_ms: 1_000_000,
            price: 90000.0,
            side: Side::Short, // 空入场
            strategy: Some("btp2".into()),
        };
        let snap = make_min_snapshot(1_000_000, vec![slice], vec![fill]);
        let mut snap = snap;
        let mut symbols = snap.params.symbols.clone();
        symbols.push(crate::types::SymbolStrategy {
            symbol: "BTC-USDT-SWAP".into(),
            group: "g".into(),
            leverage: 2.0,
            resistance_band: None,
            btp1: None,
            btp2: None,
            exit: Some(ExitParams {
                enabled: true,
                r9_lock_enabled: false,
                r9_lock_interval_ms: 180_000,
                r9_profit_min_bps: 0.0,
                r10_enabled: true,
                r10_event_min_r: 0.5,
                r10_new_entry_window_ms: 5_000,
            }),
        });
        snap.params = crate::types::StrategySet { symbols };
        let intents = tick(&snap);
        assert!(intents.is_empty(), "side mismatch → no trigger");
    }

    #[test]
    fn r10_min_r_gate_blocks_small_profit() {
        // 老 slice 浮盈刚好 0.1R < 0.5R → 不触发
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 80000.0,
            opened_ms: 500_000,
            stop: Some(75000.0), // 1R = 5000
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        // mark = 80500 → profit = 500, r_ratio = 500/5000 = 0.1 < 0.5 → 被拦截
        let mut snap = make_min_snapshot(
            1_000_000,
            vec![slice],
            vec![crate::types::FillRecord {
                symbol: "BTC-USDT-SWAP".into(),
                ts_ms: 1_000_000,
                price: 80500.0,
                side: Side::Long,
                strategy: Some("btp2".into()),
            }],
        );
        // 改 mark
        if let Some(t) = snap.tickers.first_mut() {
            t.last = 80500.0;
        }
        let mut symbols = snap.params.symbols.clone();
        symbols.push(crate::types::SymbolStrategy {
            symbol: "BTC-USDT-SWAP".into(),
            group: "g".into(),
            leverage: 2.0,
            resistance_band: None,
            btp1: None,
            btp2: None,
            exit: Some(ExitParams {
                enabled: true,
                r9_lock_enabled: false,
                r9_lock_interval_ms: 180_000,
                r9_profit_min_bps: 0.0,
                r10_enabled: true,
                r10_event_min_r: 0.5,
                r10_new_entry_window_ms: 5_000,
            }),
        });
        snap.params = crate::types::StrategySet { symbols };
        let intents = tick(&snap);
        assert!(
            intents.is_empty(),
            "profit 0.1R < min_r 0.5 → gate should block"
        );
    }

    #[test]
    fn r9_trailing_lock_steps_with_mark() {
        // v6.4 R9：持仓满一个周期 + 浮盈 → 止损抬到现价 1.2R 处
        // entry=80000, 原始止损 75000 → 1R=5000；mark=90000 → target = 90000 − 1.2×5000 = 84000
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 80000.0,
            opened_ms: 820_000, // duration = 180_000，正好落在整点窗口
            stop: Some(75000.0),
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let mut snap = make_min_snapshot(1_000_000, vec![slice], vec![]);
        let mut symbols = snap.params.symbols.clone();
        symbols.push(crate::types::SymbolStrategy {
            symbol: "BTC-USDT-SWAP".into(),
            group: "g".into(),
            leverage: 2.0,
            resistance_band: None,
            btp1: None,
            btp2: None,
            exit: Some(ExitParams {
                enabled: true,
                r9_lock_enabled: true,
                r9_lock_interval_ms: 180_000,
                r9_profit_min_bps: 0.0,
                r10_enabled: false,
                r10_event_min_r: 0.5,
                r10_new_entry_window_ms: 5_000,
            }),
        });
        snap.params = crate::types::StrategySet { symbols };
        let intents = tick(&snap);
        let place = intents
            .iter()
            .find(|i| i.action == "place")
            .expect("R9 trailing lock should place a new stop");
        assert_eq!(place.price, 84000.0, "target = mark − 1.2R");
        assert!(place.reduce_only);
        assert!(place.reason.starts_with("exit_be_btp1_lock"));
    }

    #[test]
    fn r9_never_looser_than_original_stop() {
        // 浮盈 0.0125R → target = 80100 − 6000 = 74100 < 原始止损 75000
        // → R1「只收紧」拒绝，不挂出比原始止损更松的单
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 10.0,
            entry: 80000.0,
            opened_ms: 820_000,
            stop: Some(75000.0),
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let mut snap = make_min_snapshot(1_000_000, vec![slice], vec![]);
        if let Some(t) = snap.tickers.first_mut() {
            t.last = 80100.0; // 浮盈 100
        }
        let mut symbols = snap.params.symbols.clone();
        symbols.push(crate::types::SymbolStrategy {
            symbol: "BTC-USDT-SWAP".into(),
            group: "g".into(),
            leverage: 2.0,
            resistance_band: None,
            btp1: None,
            btp2: None,
            exit: Some(ExitParams {
                enabled: true,
                r9_lock_enabled: true,
                r9_lock_interval_ms: 180_000,
                r9_profit_min_bps: 0.0,
                r10_enabled: false,
                r10_event_min_r: 0.5,
                r10_new_entry_window_ms: 5_000,
            }),
        });
        snap.params = crate::types::StrategySet { symbols };
        let intents = tick(&snap);
        assert!(
            intents.is_empty(),
            "target looser than original stop → R1 must reject, got {intents:?}"
        );
    }
}
