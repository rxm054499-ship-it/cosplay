//! 离场动作契约：策略只能通过 `ExitRequest` 表达离场意图，由总阀门统一出单。
//!
//! 设计约束（见 docs/strategy/exit_governor_architecture.md §3）：
//! - 策略不直接构造 reduce_only 意图；
//! - 总阀门只能收紧止损（多单抬高、空单下移），不能放宽；
//! - 数量不得超过该策略 slice 的未平数量。

/// 离场动作的来源标签，统一生成 reason：`exit_<tag>_<strategy>[_place|_cancel]`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitTag {
    /// 硬止损（策略给的初始止损或强制离场）。
    Sl,
    /// 止盈。
    Tp,
    /// 总阀门：保本锁（盈利且久持 → 抬到不亏）。
    Be,
    /// 总阀门：阶梯锁盈。
    Lock,
    /// 总阀门：时间止损兜底。
    Time,
    /// 总阀门：跟踪止损。
    Trail,
}

impl ExitTag {
    pub fn as_str(self) -> &'static str {
        match self {
            ExitTag::Sl => "sl",
            ExitTag::Tp => "tp",
            ExitTag::Be => "be",
            ExitTag::Lock => "lock",
            ExitTag::Time => "time",
            ExitTag::Trail => "trail",
        }
    }
}

/// 一次离场计划中的单个动作。
#[derive(Debug, Clone, PartialEq)]
pub enum ExitAction {
    /// 挂/改止损（reduce_only algo_sl）。
    PlaceStop { price: f64, tag: ExitTag },
    /// 挂/改止盈（reduce_only algo_tp）。
    PlaceTarget { price: f64 },
    CancelStop,
    CancelTarget,
    /// 市价减仓；`fraction` 相对该 slice 未平数量（0~1）。
    MarketExit {
        reason: &'static str,
        fraction: f64,
    },
}

/// 一个策略在某一 tick 的全部离场意图。
#[derive(Debug, Clone, PartialEq)]
pub struct ExitRequest {
    pub actions: Vec<ExitAction>,
    /// 0=风控强平 1=硬止损 2=保本锁 3=时间止损 4=策略止盈 5=移动止损。
    pub priority: u8,
    /// true = 总阀门不可推翻（硬止损/强平）。
    pub hard: bool,
}

impl ExitRequest {
    pub fn empty(priority: u8) -> Self {
        Self {
            actions: Vec::new(),
            priority,
            hard: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
}

/// 策略自己的离场规则（每个策略只关心自己的 slice）。
pub trait ExitPolicy {
    /// 每 tick：给出本策略希望的动作；空请求 = 不动。
    fn manage(&self, slice: &crate::types::StrategyPosition, now_ms: i64) -> ExitRequest;
}
