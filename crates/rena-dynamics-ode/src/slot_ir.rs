use crate::expr::{BinOp, CmpOp, FuncName};
use rena_world_spi::{BoundaryKind, LookupTable, SpiError, StockKey};

#[derive(Debug, Clone, Copy)]
pub(crate) enum SlotErrKind {
    Parse,
    UnknownEntity,
    UnknownProperty,
}

impl SlotErrKind {
    pub(crate) fn into_error(self, msg: &str) -> SpiError {
        match self {
            Self::Parse => SpiError::ParseError(msg.to_string()),
            Self::UnknownEntity => SpiError::UnknownEntity(msg.to_string()),
            Self::UnknownProperty => SpiError::UnknownProperty(msg.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum SlotExpr {
    Number(f64),
    Stock(usize),
    Aux(usize),
    Delay(usize),
    Lookup {
        table_idx: usize,
        arg: Box<SlotExpr>,
        table_name: String,
    },
    UnaryNeg(Box<SlotExpr>),
    Binary {
        op: BinOp,
        left: Box<SlotExpr>,
        right: Box<SlotExpr>,
    },
    Compare {
        op: CmpOp,
        left: Box<SlotExpr>,
        right: Box<SlotExpr>,
    },
    IfElse {
        cond: Box<SlotExpr>,
        then_e: Box<SlotExpr>,
        else_e: Box<SlotExpr>,
    },
    Aggregate {
        func: FuncName,
        items: Vec<SlotExpr>,
    },
    Call {
        func: FuncName,
        args: Vec<SlotExpr>,
    },
    Error {
        kind: SlotErrKind,
        msg: String,
    },
}

pub(crate) struct SlotAux {
    pub aux_id: String,
    pub expr: SlotExpr,
}

pub(crate) struct SlotDelay {
    pub chain_id: String,
    pub order: f64,
    pub input: SlotExpr,
    pub tau_output: SlotExpr,
    pub tau_deriv: SlotExpr,
    pub stage_slots: Vec<usize>,
    pub last_stage_slot: Option<usize>,
}

pub(crate) struct SlotFlow {
    pub template_id: String,
    pub rate: SlotExpr,
    pub active_when: Option<SlotExpr>,
    pub outflow_slot: Option<usize>,
    pub inflow_slot: Option<usize>,
}

pub(crate) struct SlotThreshold {
    pub raw_condition: String,
    pub condition: SlotExpr,
}

pub(crate) struct SlotBoundary {
    pub slot: usize,
    pub entity: String,
    pub property: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub kind: BoundaryKind,
}

pub(crate) struct SlotProgram {
    pub stock_keys: Vec<StockKey>,
    pub init_stocks: Vec<f64>,
    pub lookup_tables: Vec<LookupTable>,
    pub aux: Vec<SlotAux>,
    pub delays: Vec<SlotDelay>,
    pub flows: Vec<SlotFlow>,
    pub thresholds: Vec<SlotThreshold>,
    pub boundaries: Vec<SlotBoundary>,
    pub has_active_when: bool,
    pub has_depletion_boundary: bool,
}
