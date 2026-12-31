pub use crate::dim_check::{infer_and_check_dimensions, infer_and_check_dimensions_with_context};
pub use crate::expr_ast::{
    check_ast_depth_iter, collect_aux_deps, collect_lookup_tables, collect_target_usage,
    format_expr,
};
pub use crate::expr_eval::{
    eval_expr_with_context, eval_expr_with_margin, safe_clamp, EvalContext,
};
use crate::expr_lexer::{tokenize, Token};
use rena_world_spi::{DimensionVector, SpiError, SpiResult};

pub const MAX_EXPR_LEN: usize = 4096;
pub const MAX_EXPR_TOKENS: usize = 1024;
pub const MAX_EXPR_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuncName {
    Min,
    Max,
    Abs,
    Clamp,
    IfElse,
    Step,
    Exp,
    Ln,
    Pow,
    Sqrt,
    Delay1,
    Delay3,
    Sum,
    Avg,
    Count,
}

impl FuncName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Min => "min",
            Self::Max => "max",
            Self::Abs => "abs",
            Self::Clamp => "clamp",
            Self::IfElse => "if_else",
            Self::Step => "step",
            Self::Exp => "exp",
            Self::Ln => "ln",
            Self::Pow => "pow",
            Self::Sqrt => "sqrt",
            Self::Delay1 => "delay1",
            Self::Delay3 => "delay3",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Count => "count",
        }
    }

    pub fn is_aggregate(self) -> bool {
        matches!(
            self,
            Self::Sum | Self::Avg | Self::Count | Self::Min | Self::Max
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Number {
        value: f64,
        unit: Option<DimensionVector>,
    },
    Field {
        target: String,
        prop: String,
    },
    EntityRef(String),
    Lookup {
        table: String,
        arg: Box<Expr>,
    },
    UnaryNeg(Box<Expr>),
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Compare {
        op: CmpOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        func: FuncName,
        args: Vec<Expr>,
    },
}

pub fn parse_expr(src: &str) -> SpiResult<Expr> {
    let tokens = tokenize(src)?;
    let mut p = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let expr = p.parse_cmp()?;
    if p.pos < p.tokens.len() {
        return Err(SpiError::ParseError(format!(
            "unexpected trailing token in expression '{src}': {:?}",
            p.tokens[p.pos]
        )));
    }
    check_ast_depth_iter(&expr, MAX_EXPR_DEPTH)?;
    Ok(expr)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> SpiResult<T>) -> SpiResult<T> {
        if self.depth >= MAX_EXPR_DEPTH {
            return Err(SpiError::ParseError(format!(
                "expression nesting depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"
            )));
        }
        self.depth += 1;
        let res = f(self);
        self.depth -= 1;
        res
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }
    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }
    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_cmp(&mut self) -> SpiResult<Expr> {
        let left = self.parse_add()?;
        let op = match self.peek() {
            Some(Token::Lt) => CmpOp::Lt,
            Some(Token::Le) => CmpOp::Le,
            Some(Token::Gt) => CmpOp::Gt,
            Some(Token::Ge) => CmpOp::Ge,
            Some(Token::EqEq) => CmpOp::Eq,
            Some(Token::Ne) => CmpOp::Ne,
            _ => return Ok(left),
        };
        self.pos += 1;
        let right = self.parse_add()?;
        Ok(Expr::Compare {
            op,
            left: Box::new(left),
            right: Box::new(right),
        })
    }

    fn parse_add(&mut self) -> SpiResult<Expr> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => BinOp::Add,
                Some(Token::Minus) => BinOp::Sub,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> SpiResult<Expr> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => BinOp::Mul,
                Some(Token::Slash) => BinOp::Div,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> SpiResult<Expr> {
        if matches!(self.peek(), Some(Token::Minus)) {
            self.pos += 1;
            let inner = self.with_depth(|s| s.parse_unary())?;
            return Ok(Expr::UnaryNeg(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> SpiResult<Expr> {
        match self.next() {
            Some(Token::Number(val, unit_opt)) => {
                let unit = unit_opt
                    .as_deref()
                    .map(DimensionVector::parse)
                    .transpose()?;
                Ok(Expr::Number { value: val, unit })
            }
            Some(Token::LParen) => {
                let inner = self.with_depth(|s| s.parse_cmp())?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err(SpiError::ParseError("missing closing ')'".into()));
                }
                Ok(inner)
            }
            Some(Token::Ident(name)) => self.parse_ident_expr(name),
            other => Err(SpiError::ParseError(format!(
                "unexpected token in expression: {other:?}"
            ))),
        }
    }

    fn parse_ident_expr(&mut self, name: String) -> SpiResult<Expr> {
        if matches!(self.peek(), Some(Token::LParen)) {
            self.pos += 1;
            if name == "lookup" {
                return self.parse_lookup_call();
            }
            let func = match name.as_str() {
                "min" => FuncName::Min,
                "max" => FuncName::Max,
                "abs" => FuncName::Abs,
                "clamp" => FuncName::Clamp,
                "if_else" | "if_then_else" => FuncName::IfElse,
                "step" => FuncName::Step,
                "exp" => FuncName::Exp,
                "ln" => FuncName::Ln,
                "pow" => FuncName::Pow,
                "sqrt" => FuncName::Sqrt,
                "delay1" => FuncName::Delay1,
                "delay3" => FuncName::Delay3,
                "sum" => FuncName::Sum,
                "avg" => FuncName::Avg,
                "count" => FuncName::Count,
                _ => {
                    return Err(SpiError::ParseError(format!(
                        "unsupported function '{name}'"
                    )))
                }
            };
            let mut args = Vec::new();
            if !matches!(self.peek(), Some(Token::RParen)) {
                loop {
                    if func == FuncName::Count
                        && args.is_empty()
                        && matches!(self.peek(), Some(Token::Ident(_)))
                        && matches!(self.peek_at(1), Some(Token::RParen | Token::Comma))
                    {
                        if let Some(Token::Ident(alias)) = self.next() {
                            args.push(Expr::EntityRef(alias));
                        }
                    } else {
                        args.push(self.with_depth(|s| s.parse_cmp())?);
                    }
                    if matches!(self.peek(), Some(Token::Comma)) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            }
            if !matches!(self.next(), Some(Token::RParen)) {
                return Err(SpiError::ParseError(format!(
                    "missing ')' in call to '{name}'"
                )));
            }
            return Ok(Expr::Call { func, args });
        }
        if matches!(self.peek(), Some(Token::Dot)) {
            self.pos += 1;
            let Some(Token::Ident(prop)) = self.next() else {
                return Err(SpiError::ParseError(format!(
                    "expected property name after '{name}.'"
                )));
            };
            return Ok(Expr::Field { target: name, prop });
        }
        Err(SpiError::ParseError(format!(
            "bare identifier '{name}' must use target.property form"
        )))
    }

    fn parse_lookup_call(&mut self) -> SpiResult<Expr> {
        let table = match self.next() {
            Some(Token::StringLit(s)) => s,
            Some(Token::Ident(id)) if matches!(self.peek(), Some(Token::Comma)) => id,
            other => {
                return Err(SpiError::ParseError(format!(
                    "lookup() first argument must be table name, got {other:?}"
                )));
            }
        };
        if table.trim().is_empty() {
            return Err(SpiError::ParseError(
                "lookup() table name must not be empty".into(),
            ));
        }
        if !matches!(self.next(), Some(Token::Comma)) {
            return Err(SpiError::ParseError(
                "lookup() requires comma before input expression".into(),
            ));
        }
        let arg = self.with_depth(|s| s.parse_cmp())?;
        if !matches!(self.next(), Some(Token::RParen)) {
            return Err(SpiError::ParseError(
                "missing ')' in call to 'lookup'".into(),
            ));
        }
        Ok(Expr::Lookup {
            table,
            arg: Box::new(arg),
        })
    }
}
