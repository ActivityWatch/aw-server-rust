use std::time::Instant;
use std::{borrow::Cow, collections::HashMap};

use crate::functions;

use aw_datastore::Datastore;
use aw_models::TimeInterval;

use crate::ast::*;
use crate::DataType;
use crate::QueryError;

pub type VarEnv = HashMap<String, DataType>;

fn init_env(ti: &TimeInterval) -> VarEnv {
    let mut env = HashMap::new();
    env.insert("TIMEINTERVAL".to_string(), DataType::String(ti.to_string()));
    functions::fill_env(&mut env);
    env
}

pub fn interpret_prog(
    p: Program,
    ti: &TimeInterval,
    ds: &Datastore,
    deadline: Option<Instant>,
) -> Result<DataType, QueryError> {
    let mut env = init_env(ti);
    let total = p.stmts.len();
    for (i, expr) in p.stmts.into_iter().enumerate() {
        check_deadline(deadline, &format!("statement {} of {total}", i + 1))?;
        interpret_expr(&mut env, ds, expr, deadline)?;
    }
    match env.remove("RETURN") {
        Some(ret) => Ok(ret),
        None => Err(QueryError::EmptyQuery()),
    }
}

/// Fail if `deadline` has passed. Called before every statement, at the top
/// level and inside `if` blocks, so a budget overrun stops at the next
/// statement boundary wherever it happens.
fn check_deadline(deadline: Option<Instant>, what: &str) -> Result<(), QueryError> {
    match deadline {
        Some(deadline) if Instant::now() >= deadline => {
            Err(QueryError::TimeBudgetExceeded(format!(
                "query stopped before {what}: time budget exceeded \
                 (split the query into shorter timeperiods, or raise query_timeout_secs)"
            )))
        }
        _ => Ok(()),
    }
}

/// Returns `true` if `expr` is pure (cannot mutate `env`) and counts how many
/// times `Var(target)` appears anywhere inside it.
fn count_pure_var_refs(expr: &Expr, target: &str) -> Option<usize> {
    use crate::ast::Expr_::*;
    match &expr.node {
        Bool(_) | Number(_) | String(_) => Some(0),
        Var(name) => Some(usize::from(name == target)),
        List(items) => {
            let mut total = 0usize;
            for item in items {
                total += count_pure_var_refs(item, target)?;
            }
            Some(total)
        }
        Dict(entries) => {
            let mut total = 0usize;
            for v in entries.values() {
                total += count_pure_var_refs(v, target)?;
            }
            Some(total)
        }
        Add(a, b) | Sub(a, b) | Mul(a, b) | Div(a, b) | Mod(a, b) | Equal(a, b) => {
            Some(count_pure_var_refs(a, target)? + count_pure_var_refs(b, target)?)
        }
        Assign(_, _) | Return(_) | If(_) | Function(_, _) => None,
    }
}

fn interpret_expr(
    env: &mut HashMap<String, DataType>,
    ds: &Datastore,
    expr: Expr,
    deadline: Option<Instant>,
) -> Result<DataType, QueryError> {
    use crate::ast::Expr_::*;
    match expr.node {
        Add(a, b) => {
            let a_res = interpret_expr(env, ds, *a, deadline)?;
            let b_res = interpret_expr(env, ds, *b, deadline)?;
            let res = match a_res {
                DataType::Number(n1) => match b_res {
                    DataType::Number(n2) => DataType::Number(n1 + n2),
                    _ => {
                        return Err(QueryError::InvalidType(
                            "Cannot use + on something that is not a number with a number!"
                                .to_string(),
                        ))
                    }
                },
                DataType::List(mut l1) => match b_res {
                    DataType::List(mut l2) => {
                        l1.append(&mut l2);
                        DataType::List(l1)
                    }
                    _ => {
                        return Err(QueryError::InvalidType(
                            "Cannot use + on something that is not a list with a list!".to_string(),
                        ))
                    }
                },
                DataType::String(s1) => match b_res {
                    DataType::String(s2) => {
                        let mut new_string = s1;
                        new_string.push_str(&s2);
                        DataType::String(new_string)
                    }
                    _ => {
                        return Err(QueryError::InvalidType(
                            "Cannot use + on something that is not a list with a list!".to_string(),
                        ))
                    }
                },
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot use + on something that is not a number, list or string!"
                            .to_string(),
                    ))
                }
            };
            Ok(res)
        }
        Sub(a, b) => {
            let a_res = interpret_expr(env, ds, *a, deadline)?;
            let b_res = interpret_expr(env, ds, *b, deadline)?;
            let a_num = match a_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            let b_num = match b_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            Ok(DataType::Number(a_num - b_num))
        }
        Mul(a, b) => {
            let a_res = interpret_expr(env, ds, *a, deadline)?;
            let b_res = interpret_expr(env, ds, *b, deadline)?;
            let a_num = match a_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            let b_num = match b_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            Ok(DataType::Number(a_num * b_num))
        }
        Div(a, b) => {
            let a_res = interpret_expr(env, ds, *a, deadline)?;
            let b_res = interpret_expr(env, ds, *b, deadline)?;
            let a_num = match a_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            let b_num = match b_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            if b_num == 0.0 {
                return Err(QueryError::MathError(
                    "Tried to divide by zero!".to_string(),
                ));
            }
            Ok(DataType::Number(a_num / b_num))
        }
        Mod(a, b) => {
            let a_res = interpret_expr(env, ds, *a, deadline)?;
            let b_res = interpret_expr(env, ds, *b, deadline)?;
            let a_num = match a_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            let b_num = match b_res {
                DataType::Number(n) => n,
                _ => {
                    return Err(QueryError::InvalidType(
                        "Cannot sub something that is not a number!".to_string(),
                    ))
                }
            };
            if b_num == 0.0 {
                return Err(QueryError::MathError(
                    "Cannot take the remainder with a zero divisor".to_string(),
                ));
            }
            Ok(DataType::Number(a_num % b_num))
        }
        Equal(lhs, rhs) => {
            let lhs_res = interpret_expr(env, ds, *lhs, deadline)?;
            let rhs_res = interpret_expr(env, ds, *rhs, deadline)?;
            Ok(DataType::Bool(lhs_res.query_eq(&rhs_res)?))
        }
        Assign(var, b) => {
            // Fast path for self-reassignment pipelines (`events = flood(events);`):
            // when `var` is overwritten by a function call whose arguments are pure
            // and reference `var` exactly once as a top-level argument, move `var`
            // out of `env` instead of deep-cloning its entire event list.
            if var != "TIMEINTERVAL" {
                if let Function(ref fname, ref args_box) = b.node {
                    if fname != &var {
                        if let List(ref arg_exprs) = args_box.node {
                            let is_move_safe_builtin = matches!(
                                env.get(fname.as_str()),
                                Some(DataType::Function(_, fun))
                                    if functions::is_env_independent_builtin(*fun)
                            );
                            if is_move_safe_builtin {
                                let mut total_refs = 0usize;
                                let mut move_idx: Option<usize> = None;
                                let mut pure = true;
                                for (i, arg) in arg_exprs.iter().enumerate() {
                                    match count_pure_var_refs(arg, &var) {
                                        Some(c) => {
                                            total_refs += c;
                                            if c == 1
                                                && matches!(&arg.node, Var(name) if name == &var)
                                            {
                                                move_idx = Some(i);
                                            }
                                        }
                                        None => {
                                            pure = false;
                                            break;
                                        }
                                    }
                                }
                                if pure && total_refs == 1 {
                                    if let Some(target_idx) = move_idx {
                                        let Function(fname, args_box) = b.node else {
                                            unreachable!()
                                        };
                                        let List(arg_exprs) = args_box.node else {
                                            unreachable!()
                                        };
                                        let mut eval_args = Vec::with_capacity(arg_exprs.len());
                                        for (i, arg_expr) in arg_exprs.into_iter().enumerate() {
                                            if i == target_idx {
                                                let moved = env.remove(&var).ok_or_else(|| {
                                                    QueryError::VariableNotDefined(var.clone())
                                                })?;
                                                eval_args.push(moved);
                                            } else {
                                                eval_args.push(interpret_expr(
                                                    env, ds, arg_expr, deadline,
                                                )?);
                                            }
                                        }
                                        let fun = match env.get(fname.as_str()) {
                                            Some(DataType::Function(_, fun)) => *fun,
                                            _ => unreachable!(),
                                        };
                                        let val = fun(eval_args, env, ds)?;
                                        env.insert(var, val);
                                        return Ok(DataType::None());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let val = interpret_expr(env, ds, *b, deadline)?;
            env.insert(var, val);
            Ok(DataType::None())
        }
        // This clone is the one necessary copy per variable reference: the env
        // must retain the value since it may be referenced again, while
        // function arguments and transforms need owned events.
        Var(var) => match env.get(&var) {
            Some(v) => Ok(v.clone()),
            None => Err(QueryError::VariableNotDefined(var.to_string())),
        },
        Bool(lit) => Ok(DataType::Bool(lit)),
        Number(lit) => Ok(DataType::Number(lit)),
        String(litstr) => Ok(DataType::String(litstr)),
        Return(e) => {
            let val = interpret_expr(env, ds, *e, deadline)?;
            // TODO: Once RETURN is deprecated we can fix this
            env.insert("RETURN".to_string(), val);
            Ok(DataType::None())
        }
        If(ifs) => {
            for (cond, block) in ifs {
                let c = interpret_expr(env, ds, *cond, deadline)?;
                if c.query_eq(&DataType::Bool(true))? {
                    for expr in block {
                        check_deadline(deadline, "the next statement of an if block")?;
                        interpret_expr(env, ds, expr, deadline)?;
                    }
                    break;
                }
            }
            Ok(DataType::None())
        }
        Function(fname, e) => {
            // Borrow variables only when every argument is an atom. Evaluating
            // arbitrary arguments may assign to the environment, including the
            // function binding itself, so those retain the owned evaluation path.
            if let Expr_::List(exprs) = &e.node {
                if exprs.iter().all(|expr| {
                    matches!(
                        expr.node,
                        Expr_::Var(_) | Expr_::Bool(_) | Expr_::Number(_) | Expr_::String(_)
                    )
                }) {
                    if let Some(DataType::ReadOnlyFunction(_, fun)) = env.get(&fname) {
                        let args: Result<Vec<Cow<'_, DataType>>, QueryError> = exprs
                            .iter()
                            .map(|expr| {
                                Ok(match &expr.node {
                                    Expr_::Var(name) => {
                                        Cow::Borrowed(env.get(name).ok_or_else(|| {
                                            QueryError::VariableNotDefined(name.clone())
                                        })?)
                                    }
                                    Expr_::Bool(value) => Cow::Owned(DataType::Bool(*value)),
                                    Expr_::Number(value) => Cow::Owned(DataType::Number(*value)),
                                    Expr_::String(value) => {
                                        Cow::Owned(DataType::String(value.clone()))
                                    }
                                    _ => unreachable!(),
                                })
                            })
                            .collect();
                        let args = args?;
                        let refs: Vec<_> = args.iter().map(|arg| arg.as_ref()).collect();
                        return fun(&refs, env, ds);
                    }
                }
            }
            let args = match interpret_expr(env, ds, *e, deadline)? {
                DataType::List(l) => l,
                _ => unreachable!(),
            };
            let var = match env.get(&fname[..]) {
                Some(v) => v,
                None => return Err(QueryError::VariableNotDefined(fname.clone())),
            };
            match var {
                DataType::Function(_, fun) => fun(args, env, ds),
                DataType::ReadOnlyFunction(_, fun) => {
                    let refs: Vec<_> = args.iter().collect();
                    fun(&refs, env, ds)
                }
                _ => Err(QueryError::InvalidType(fname.to_string())),
            }
        }
        List(list) => {
            let mut l = Vec::with_capacity(list.len());
            for entry in list {
                let res = interpret_expr(env, ds, entry, deadline)?;
                l.push(res);
            }
            Ok(DataType::List(l))
        }
        Dict(d) => {
            let mut dict = HashMap::with_capacity(d.len());
            for (key, val_uninterpreted) in d {
                let val = interpret_expr(env, ds, val_uninterpreted, deadline)?;
                dict.insert(key, val);
            }
            Ok(DataType::Dict(dict))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_deadline_stops_before_the_next_statement() {
        let ds = Datastore::new_in_memory(false);
        let ti =
            TimeInterval::new_from_string("2000-01-01T00:00:00Z/2000-01-02T00:00:00Z").unwrap();
        let program = crate::parser::parse(crate::lexer::Lexer::new("RETURN = 1;")).unwrap();
        let expired = Instant::now() - std::time::Duration::from_secs(1);
        match interpret_prog(program, &ti, &ds, Some(expired)) {
            Err(QueryError::TimeBudgetExceeded(msg)) => {
                assert!(msg.contains("statement 1 of 1"), "{msg}")
            }
            other => panic!("expected TimeBudgetExceeded, got {other:?}"),
        }
        // Statements inside an if block are checked too: run the parsed `if`
        // expression directly, bypassing the top-level check.
        let mut program =
            crate::parser::parse(crate::lexer::Lexer::new("if True { RETURN = 1; }")).unwrap();
        let if_expr = program.stmts.remove(0);
        let mut env = init_env(&ti);
        match interpret_expr(&mut env, &ds, if_expr, Some(expired)) {
            Err(QueryError::TimeBudgetExceeded(msg)) => {
                assert!(msg.contains("if block"), "{msg}")
            }
            other => panic!("expected TimeBudgetExceeded, got {other:?}"),
        }
        assert!(!env.contains_key("RETURN"), "block body must not have run");

        // No deadline, or one in the future, runs the program as before.
        let program = crate::parser::parse(crate::lexer::Lexer::new("RETURN = 1;")).unwrap();
        let far = Instant::now() + std::time::Duration::from_secs(60);
        assert!(interpret_prog(program, &ti, &ds, Some(far)).is_ok());
    }

    fn run(code: &str, env: &mut VarEnv, ds: &Datastore) -> DataType {
        let program = crate::parser::parse(crate::lexer::Lexer::new(code)).unwrap();
        for expr in program.stmts {
            interpret_expr(env, ds, expr, None).unwrap();
        }
        env.remove("RETURN").unwrap_or(DataType::None())
    }

    #[test]
    fn read_only_arguments_borrow_the_original_value_and_support_aliases() {
        fn check(args: &[&DataType], env: &VarEnv, _: &Datastore) -> Result<DataType, QueryError> {
            assert!(std::ptr::eq(args[0], env.get("events").unwrap()));
            Ok(DataType::Bool(true))
        }
        let ds = Datastore::new_in_memory(false);
        let mut env = VarEnv::new();
        env.insert(
            "check".into(),
            DataType::ReadOnlyFunction("check".into(), check),
        );
        env.insert(
            "events".into(),
            DataType::List(vec![DataType::Event(aw_models::Event::default())]),
        );
        assert_eq!(
            run("alias = check; return alias(events);", &mut env, &ds),
            DataType::Bool(true)
        );
        assert!(env.contains_key("events"));
    }

    #[test]
    fn side_effecting_arguments_keep_snapshots_and_resolve_the_function_after_evaluation() {
        fn check(args: &[&DataType], env: &VarEnv, _: &Datastore) -> Result<DataType, QueryError> {
            assert_eq!(args[0], &DataType::List(vec![DataType::Number(1.0)]));
            assert_eq!(env["items"], DataType::List(vec![DataType::Number(2.0)]));
            Ok(DataType::Bool(true))
        }
        let ds = Datastore::new_in_memory(false);
        let mut env = VarEnv::new();
        env.insert(
            "check".into(),
            DataType::ReadOnlyFunction("check".into(), check),
        );
        // Assignment nodes are supported by the interpreter, although the
        // current parser only emits them at statement level.
        let expr = |node| Expr {
            span: crate::lexer::Span {
                lo: 0,
                hi: 0,
                line: 1,
            },
            node,
        };
        for rebind in [false, true] {
            env.insert("items".into(), DataType::List(vec![DataType::Number(1.0)]));
            env.insert(
                "f".into(),
                if rebind {
                    DataType::Number(0.0)
                } else {
                    env["check"].clone()
                },
            );
            let mut args = vec![
                expr(Expr_::Var("items".into())),
                expr(Expr_::Assign(
                    "items".into(),
                    Box::new(expr(Expr_::List(vec![expr(Expr_::Number(2.0))]))),
                )),
            ];
            if rebind {
                args.push(expr(Expr_::Assign(
                    "f".into(),
                    Box::new(expr(Expr_::Var("check".into()))),
                )));
            }
            let call = expr(Expr_::Function(
                "f".into(),
                Box::new(expr(Expr_::List(args))),
            ));
            assert_eq!(
                interpret_expr(&mut env, &ds, call, None).unwrap(),
                DataType::Bool(true)
            );
        }
    }

    #[test]
    fn read_only_builtins_keep_values_available_and_accept_computed_arguments() {
        let ds = Datastore::new_in_memory(false);
        let mut env = VarEnv::new();
        functions::fill_env(&mut env);
        let event = aw_models::Event {
            duration: chrono::Duration::seconds(3),
            ..Default::default()
        };
        env.insert(
            "events".into(),
            DataType::List(vec![DataType::Event(event)]),
        );
        assert_eq!(run("total = sum_durations; a = total(events); b = total(events + events); return a + b;", &mut env, &ds), DataType::Number(9.0));
        assert_eq!(
            run(
                "values = [1, 2]; f = contains; a = f(values, 2); return [a, values];",
                &mut env,
                &ds
            ),
            DataType::List(vec![
                DataType::Bool(true),
                DataType::List(vec![DataType::Number(1.0), DataType::Number(2.0)])
            ])
        );
    }

    #[test]
    fn self_reassignment_moves_single_ref_and_preserves_multi_ref() {
        fn snapshot(
            _args: Vec<DataType>,
            env: &VarEnv,
            _: &Datastore,
        ) -> Result<DataType, QueryError> {
            // Custom QueryFn callbacks are NOT in the env-independent builtin
            // allowlist, so `events` must remain present in `env` during `events = snapshot(events)`.
            Ok(env
                .get("events")
                .expect("custom QueryFn must still observe target binding in env")
                .clone())
        }
        let ds = Datastore::new_in_memory(false);
        let mut env = VarEnv::new();
        functions::fill_env(&mut env);
        env.insert(
            "snapshot".into(),
            DataType::Function("snapshot".into(), snapshot),
        );
        // Verify built-in transform allowlist includes standard pipeline ops and excludes custom callbacks.
        match env.get("sort_by_duration") {
            Some(DataType::Function(_, f)) => assert!(functions::is_env_independent_builtin(*f)),
            _ => panic!("expected sort_by_duration builtin"),
        }
        assert!(!functions::is_env_independent_builtin(snapshot));

        let e1 = aw_models::Event {
            duration: chrono::Duration::seconds(5),
            ..Default::default()
        };
        let e2 = aw_models::Event {
            duration: chrono::Duration::seconds(10),
            ..Default::default()
        };
        env.insert(
            "events".into(),
            DataType::List(vec![DataType::Event(e1), DataType::Event(e2)]),
        );
        // Custom QueryFn still sees `events` in `env`; built-in single-ref pipeline moves without cloning.
        let out = run(
            "events = snapshot(events); events = sort_by_duration(events); events = limit_events(events, 1); return sum_durations(events);",
            &mut env,
            &ds,
        );
        assert_eq!(out, DataType::Number(10.0));

        // Multi-ref self-reassignment (`concat(events, events)`) must NOT move early
        let doubled = run(
            "events = concat(events, events); return sum_durations(events);",
            &mut env,
            &ds,
        );
        assert_eq!(doubled, DataType::Number(20.0));
    }
}
