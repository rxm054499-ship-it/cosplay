//! 总阀门：只收紧、不放开，只夹数量、不做行情判断。
//!
//! 规则（见 docs/strategy/exit_governor_architecture.md §4.2）：
//! - R1 只收紧：多单止损只能抬高，空单只能下移；放宽动作直接丢弃；
//! - R5 数量上限：市价减仓比例夹到 0~1（相对该 slice 未平数量）；
//! - R6 同 tick 唯一：同一类动作只保留最后一个（先撤后挂，只留最终态）；
//! - R7 优先级：强平 > 硬止损 > 保本锁 > 时间止损 > 策略止盈 > 移动止损。

use crate::types::{Side, StrategyPosition};

use super::policy::{ExitAction, ExitRequest};

/// R1：新止损是否比旧止损更紧（或尚无止损）。
pub fn tightens(slice: &StrategyPosition, price: f64) -> bool {
    match slice.stop {
        None => true,
        Some(old) => match slice.side {
            Side::Long => price >= old,
            Side::Short => price <= old,
        },
    }
}

/// 按 R1/R5/R6 过滤一个请求；不放宽、不超量、同 tick 只留最终态。
pub fn gate(mut req: ExitRequest, slice: &StrategyPosition) -> ExitRequest {
    if req.is_empty() {
        return req;
    }
    // R1：丢掉会放宽止损的动作。
    req.actions.retain(|action| match action {
        ExitAction::PlaceStop { price, .. } => tightens(slice, *price),
        _ => true,
    });
    // R5：减仓比例夹紧。
    for action in req.actions.iter_mut() {
        if let ExitAction::MarketExit { fraction, .. } = action {
            *fraction = fraction.clamp(0.0, 1.0);
        }
    }
    // R6：同类动作只保留最后一个（后写的覆盖先写的）。
    let mut deduped: Vec<ExitAction> = Vec::with_capacity(req.actions.len());
    for action in req.actions.drain(..) {
        if let Some(slot) = deduped.iter_mut().find(|old| same_kind(old, &action)) {
            *slot = action;
        } else {
            deduped.push(action);
        }
    }
    req.actions = deduped;
    req
}

fn same_kind(a: &ExitAction, b: &ExitAction) -> bool {
    matches!(
        (a, b),
        (ExitAction::PlaceStop { .. }, ExitAction::PlaceStop { .. })
            | (ExitAction::PlaceTarget { .. }, ExitAction::PlaceTarget { .. })
            | (ExitAction::CancelStop, ExitAction::CancelStop)
            | (ExitAction::CancelTarget, ExitAction::CancelTarget)
            | (ExitAction::MarketExit { .. }, ExitAction::MarketExit { .. })
    )
}

/// R7：合并同一 slice 的多个请求。硬请求不可被低优先级覆盖。
pub fn merge(reqs: Vec<ExitRequest>) -> ExitRequest {
    let mut merged = ExitRequest::empty(0);
    for req in reqs {
        if req.is_empty() {
            continue;
        }
        let take = if merged.is_empty() {
            true
        } else if req.hard && !merged.hard {
            true
        } else {
            !merged.hard && req.priority > merged.priority
        };
        if take {
            merged.priority = req.priority;
            merged.hard = req.hard;
            merged.actions = req.actions;
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(side: Side, stop: Option<f64>) -> StrategyPosition {
        StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side,
            qty: 1.0,
            entry: 100.0,
            opened_ms: 0,
            stop,
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        }
    }

    #[test]
    fn long_stop_can_only_rise() {
        let s = slice(Side::Long, Some(95.0));
        assert!(tightens(&s, 96.0));
        assert!(tightens(&s, 95.0));
        assert!(!tightens(&s, 94.0));
        let req = ExitRequest {
            actions: vec![ExitAction::PlaceStop {
                price: 94.0,
                tag: super::super::policy::ExitTag::Be,
            }],
            priority: 2,
            hard: false,
        };
        assert!(gate(req, &s).is_empty());
    }

    #[test]
    fn short_stop_can_only_fall() {
        let s = slice(Side::Short, Some(105.0));
        assert!(tightens(&s, 104.0));
        assert!(!tightens(&s, 106.0));
    }

    #[test]
    fn market_exit_fraction_is_clamped() {
        let s = slice(Side::Long, None);
        let req = ExitRequest {
            actions: vec![ExitAction::MarketExit {
                reason: "btp1_force_exit",
                fraction: 2.5,
            }],
            priority: 1,
            hard: true,
        };
        match gate(req, &s).actions.as_slice() {
            [ExitAction::MarketExit { fraction, .. }] => assert_eq!(*fraction, 1.0),
            other => panic!("unexpected actions: {other:?}"),
        }
    }

    #[test]
    fn hard_request_wins_merge() {
        let soft = ExitRequest {
            actions: vec![ExitAction::PlaceTarget { price: 120.0 }],
            priority: 4,
            hard: false,
        };
        let hard = ExitRequest {
            actions: vec![ExitAction::MarketExit {
                reason: "btp1_force_exit",
                fraction: 1.0,
            }],
            priority: 1,
            hard: true,
        };
        assert!(merge(vec![soft, hard.clone()]).actions == hard.actions);
    }
}
