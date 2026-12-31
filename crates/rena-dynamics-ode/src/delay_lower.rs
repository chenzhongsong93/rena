use crate::compile_match::resolve_bindings;
use crate::expr::{collect_target_usage, format_expr, parse_expr, Expr, FuncName, MAX_EXPR_DEPTH};
use rena_rdf::term::Quad;
use rena_world_spi::{
    CompiledDelayChain, DelaySpec, PrefixMap, SpiError, SpiResult, StockKey, WorldView,
    SYS_DELAY_LEVEL_PROP, SYS_DELAY_PREFIX,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn compile_explicit_delays(
    view: &dyn WorldView,
    quads: &[Quad],
    prefixes: &PrefixMap,
    specs: &[DelaySpec],
    delay_chains: &mut Vec<CompiledDelayChain>,
    stock_keys_set: &mut BTreeSet<StockKey>,
) -> SpiResult<()> {
    for spec in specs {
        let (mut bare, mut agg) = collect_target_usage(&parse_expr(&spec.input_expression)?);
        let (tb, ta) = collect_target_usage(&parse_expr(&spec.delay_time_expression)?);
        bare.extend(tb);
        agg.extend(ta);
        if let Some(init_s) = &spec.initial_output_expression {
            let (ib, ia) = collect_target_usage(&parse_expr(init_s)?);
            bare.extend(ib);
            agg.extend(ia);
        }
        let entities: Vec<Option<String>> = match &spec.match_type {
            None => vec![None],
            Some(ty) => {
                let mut e = view.entities_of_type(ty);
                e.sort();
                e.dedup();
                e.into_iter().map(Some).collect()
            }
        };
        for ent_opt in entities {
            let (env_single, env_multi) = match &ent_opt {
                None => (BTreeMap::new(), BTreeMap::new()),
                Some(ent) => {
                    let var = spec.var.clone().unwrap_or_else(|| "self".to_string());
                    match resolve_bindings(
                        view,
                        quads,
                        prefixes,
                        ent,
                        &var,
                        &spec.bindings,
                        &bare,
                        &agg,
                        &format!("delay '{}'", spec.id),
                    )? {
                        Some(pair) => pair,
                        None => continue,
                    }
                }
            };
            let chain_id = match &ent_opt {
                None => sanitize_delay_id_part(&spec.id),
                Some(ent) => format!(
                    "{}_{}",
                    sanitize_delay_id_part(&spec.id),
                    sanitize_delay_id_part(ent)
                ),
            };
            let stage_keys = (0..spec.order)
                .map(|k| {
                    let sk = stage_stock_key(&chain_id, k);
                    stock_keys_set.insert(sk.clone());
                    sk
                })
                .collect();
            delay_chains.push(CompiledDelayChain {
                chain_id,
                alias_key: spec.id.clone(),
                entity: ent_opt,
                order: spec.order,
                stage_keys,
                env_entities: env_single,
                env_multi_entities: env_multi,
                input_expression: spec.input_expression.clone(),
                delay_time_expression: spec.delay_time_expression.clone(),
                initial_output_expression: spec.initial_output_expression.clone(),
            });
        }
    }
    Ok(())
}

struct LowerCtx<'a> {
    prefix: &'a str,
    entity: Option<&'a str>,
    env_entities: &'a BTreeMap<String, String>,
    env_multi_entities: &'a BTreeMap<String, Vec<String>>,
    chains_out: &'a mut Vec<CompiledDelayChain>,
    stock_keys_set: &'a mut BTreeSet<StockKey>,
}

pub fn sanitize_delay_id_part(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn stage_stock_key(chain_id: &str, stage_idx: u8) -> StockKey {
    StockKey {
        entity: format!("{SYS_DELAY_PREFIX}{chain_id}:stage:{stage_idx}"),
        property: SYS_DELAY_LEVEL_PROP.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn lower_inline_delays_in_expr(
    prefix: &str,
    entity: Option<&str>,
    env_entities: &BTreeMap<String, String>,
    env_multi_entities: &BTreeMap<String, Vec<String>>,
    expr: &Expr,
    chains_out: &mut Vec<CompiledDelayChain>,
    stock_keys_set: &mut BTreeSet<StockKey>,
) -> SpiResult<Expr> {
    let mut ctx = LowerCtx {
        prefix,
        entity,
        env_entities,
        env_multi_entities,
        chains_out,
        stock_keys_set,
    };
    lower_depth(&mut ctx, expr, 0)
}

fn lower_depth(ctx: &mut LowerCtx<'_>, expr: &Expr, depth: usize) -> SpiResult<Expr> {
    if depth > MAX_EXPR_DEPTH {
        return Err(SpiError::ParseError(format!(
            "delay lowering depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"
        )));
    }
    match expr {
        Expr::Number { .. } | Expr::Field { .. } | Expr::EntityRef(_) => Ok(expr.clone()),
        Expr::UnaryNeg(inner) => Ok(Expr::UnaryNeg(Box::new(lower_depth(
            ctx,
            inner,
            depth + 1,
        )?))),
        Expr::Lookup { table, arg } => Ok(Expr::Lookup {
            table: table.clone(),
            arg: Box::new(lower_depth(ctx, arg, depth + 1)?),
        }),
        Expr::Binary { op, left, right } => Ok(Expr::Binary {
            op: *op,
            left: Box::new(lower_depth(ctx, left, depth + 1)?),
            right: Box::new(lower_depth(ctx, right, depth + 1)?),
        }),
        Expr::Compare { op, left, right } => Ok(Expr::Compare {
            op: *op,
            left: Box::new(lower_depth(ctx, left, depth + 1)?),
            right: Box::new(lower_depth(ctx, right, depth + 1)?),
        }),
        Expr::Call { func, args } => {
            let mut lowered = Vec::with_capacity(args.len());
            for a in args {
                lowered.push(lower_depth(ctx, a, depth + 1)?);
            }
            let order = match func {
                FuncName::Delay1 => 1u8,
                FuncName::Delay3 => 3u8,
                _ => {
                    return Ok(Expr::Call {
                        func: *func,
                        args: lowered,
                    })
                }
            };
            if lowered.len() != 2 && lowered.len() != 3 {
                return Err(SpiError::ParseError(format!(
                    "{}() requires 2 or 3 arguments (input, delay_time [, initial])",
                    func.as_str()
                )));
            }
            let chain_id = format!("{}_d{}", ctx.prefix, ctx.chains_out.len());
            let stage_keys: Vec<StockKey> = (0..order)
                .map(|k| {
                    let sk = stage_stock_key(&chain_id, k);
                    ctx.stock_keys_set.insert(sk.clone());
                    sk
                })
                .collect();
            ctx.chains_out.push(CompiledDelayChain {
                chain_id: chain_id.clone(),
                alias_key: chain_id.clone(),
                entity: ctx.entity.map(str::to_string),
                order,
                stage_keys,
                env_entities: ctx.env_entities.clone(),
                env_multi_entities: ctx.env_multi_entities.clone(),
                input_expression: format_expr(&lowered[0]),
                delay_time_expression: format_expr(&lowered[1]),
                initial_output_expression: lowered.get(2).map(format_expr),
            });
            Ok(Expr::Field {
                target: "delay".into(),
                prop: chain_id,
            })
        }
    }
}
