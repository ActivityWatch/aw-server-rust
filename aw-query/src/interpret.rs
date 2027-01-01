use std::time::Instant;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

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
    mut p: Program,
    ti: &TimeInterval,
    ds: &Datastore,
    deadline: Option<Instant>,
) -> Result<DataType, QueryError> {
    mark_last_uses(&mut p);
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

/// Backward liveness pass over a parsed program. Converts `Expr_::Var` into
/// `Expr_::MoveVar` when the variable cannot be read again before reassignment
/// or program exit, allowing the interpreter to move large event lists out of
/// `env` instead of deep-cloning them.
///
/// `TIMEINTERVAL` is never promoted because `query_bucket` reads it implicitly
/// from `env`. `RETURN` starts live because `interpret_prog` removes it at exit.
fn mark_last_uses(p: &mut Program) {
    let mut live: HashSet<String> = HashSet::new();
    live.insert("RETURN".to_string());
    for stmt in p.stmts.iter_mut().rev() {
        mark_expr_last_uses(stmt, &mut live);
    }
}

fn contains_assignment(expr: &Expr) -> bool {
    match &expr.node {
        Expr_::Assign(..) | Expr_::Return(_) => true,
        Expr_::Add(a, b)
        | Expr_::Sub(a, b)
        | Expr_::Mul(a, b)
        | Expr_::Div(a, b)
        | Expr_::Mod(a, b)
        | Expr_::Equal(a, b) => contains_assignment(a) || contains_assignment(b),
        Expr_::Function(_, e) => contains_assignment(e),
        Expr_::If(branches) => branches
            .iter()
            .any(|(c, b)| contains_assignment(c) || b.iter().any(contains_assignment)),
        Expr_::List(items) => items.iter().any(contains_assignment),
        Expr_::Dict(map) => map.values().any(contains_assignment),
        Expr_::Var(_)
        | Expr_::MoveVar(_)
        | Expr_::Bool(_)
        | Expr_::Number(_)
        | Expr_::String(_) => false,
    }
}

fn collect_reads(expr: &Expr, reads: &mut HashSet<String>) {
    match &expr.node {
        Expr_::Var(name) | Expr_::MoveVar(name) => {
            reads.insert(name.clone());
        }
        Expr_::Add(a, b)
        | Expr_::Sub(a, b)
        | Expr_::Mul(a, b)
        | Expr_::Div(a, b)
        | Expr_::Mod(a, b)
        | Expr_::Equal(a, b) => {
            collect_reads(a, reads);
            collect_reads(b, reads);
        }
        Expr_::Assign(_, e) | Expr_::Return(e) => collect_reads(e, reads),
        Expr_::Function(fname, e) => {
            reads.insert(fname.clone());
            collect_reads(e, reads);
        }
        Expr_::If(branches) => {
            for (c, b) in branches {
                collect_reads(c, reads);
                for stmt in b {
                    collect_reads(stmt, reads);
                }
            }
        }
        Expr_::List(items) => {
            for item in items {
                collect_reads(item, reads);
            }
        }
        Expr_::Dict(map) => {
            for val in map.values() {
                collect_reads(val, reads);
            }
        }
        Expr_::Bool(_) | Expr_::Number(_) | Expr_::String(_) => {}
    }
}

fn mark_expr_last_uses(expr: &mut Expr, live: &mut HashSet<String>) {
    match &mut expr.node {
        Expr_::Add(a, b)
        | Expr_::Sub(a, b)
        | Expr_::Mul(a, b)
        | Expr_::Div(a, b)
        | Expr_::Mod(a, b)
        | Expr_::Equal(a, b) => {
            mark_expr_last_uses(b, live);
            mark_expr_last_uses(a, live);
        }
        Expr_::Assign(var, rhs) => {
            live.remove(var.as_str());
            mark_expr_last_uses(rhs, live);
        }
        Expr_::Return(e) => {
            live.remove("RETURN");
            mark_expr_last_uses(e, live);
        }
        Expr_::Function(fname, args) => {
            live.insert(fname.clone());
            mark_expr_last_uses(args, live);
        }
        Expr_::If(branches) => {
            let mut live_after_rest = live.clone();
            for (cond, block) in branches.iter_mut().rev() {
                let mut branch_live = live.clone();
                for stmt in block.iter_mut().rev() {
                    mark_expr_last_uses(stmt, &mut branch_live);
                }
                branch_live.extend(live_after_rest);
                mark_expr_last_uses(cond, &mut branch_live);
                live_after_rest = branch_live;
            }
            *live = live_after_rest;
        }
        Expr_::List(items) => {
            for item in items.iter_mut().rev() {
                mark_expr_last_uses(item, live);
            }
        }
        Expr_::Dict(map) => {
            // HashMap iteration order is unspecified, so an entry may move a
            // variable that a sibling also reads only if it is evaluated after
            // that sibling. The interpreter evaluates plain `MoveVar` entries
            // last for this: one plain entry per variable can take it.
            if map.values().any(contains_assignment) {
                for val in map.values() {
                    collect_reads(val, live);
                }
                return;
            }
            let mut per_entry: Vec<(&mut Expr, HashSet<String>)> = Vec::with_capacity(map.len());
            let mut counts: HashMap<String, usize> = HashMap::new();
            for val in map.values_mut() {
                let mut reads = HashSet::new();
                collect_reads(val, &mut reads);
                for name in &reads {
                    *counts.entry(name.clone()).or_insert(0) += 1;
                }
                per_entry.push((val, reads));
            }
            // An entry may move a name only it reads. One shared live set serves
            // all entries: take those names out, mark the entry, put them back.
            let live_after = live.clone();
            live.extend(counts.keys().cloned());
            let mut taken: HashSet<String> = HashSet::new();
            for (val, reads) in per_entry {
                if let Expr_::Var(name) = &mut val.node {
                    if name != "TIMEINTERVAL"
                        && !live_after.contains(name)
                        && taken.insert(name.clone())
                    {
                        val.node = Expr_::MoveVar(std::mem::take(name));
                    }
                    continue;
                }
                let sole_reads: Vec<String> = reads
                    .into_iter()
                    .filter(|name| counts[name] == 1 && !live_after.contains(name))
                    .collect();
                for name in &sole_reads {
                    live.remove(name);
                }
                mark_expr_last_uses(val, live);
                live.extend(sole_reads);
            }
        }
        Expr_::Var(name) => {
            if name != "TIMEINTERVAL" && !live.contains(name.as_str()) {
                let moved = std::mem::take(name);
                live.insert(moved.clone());
                expr.node = Expr_::MoveVar(moved);
            } else {
                live.insert(name.clone());
            }
        }
        Expr_::MoveVar(name) => {
            live.insert(name.clone());
        }
        Expr_::Bool(_) | Expr_::Number(_) | Expr_::String(_) => {}
    }
}

fn is_read_only_arg(expr: &Expr) -> bool {
    match &expr.node {
        Expr_::Var(_)
        | Expr_::MoveVar(_)
        | Expr_::Bool(_)
        | Expr_::Number(_)
        | Expr_::String(_) => true,
        Expr_::List(items) => items.iter().all(is_read_only_arg),
        Expr_::Dict(map) => map.values().all(is_read_only_arg),
        _ => false,
    }
}

fn eval_read_only_arg<'a>(expr: &Expr, env: &'a VarEnv) -> Result<Cow<'a, DataType>, QueryError> {
    match &expr.node {
        Expr_::Var(name) | Expr_::MoveVar(name) => {
            Ok(Cow::Borrowed(env.get(name).ok_or_else(|| {
                QueryError::VariableNotDefined(name.clone())
            })?))
        }
        Expr_::Bool(value) => Ok(Cow::Owned(DataType::Bool(*value))),
        Expr_::Number(value) => Ok(Cow::Owned(DataType::Number(*value))),
        Expr_::String(value) => Ok(Cow::Owned(DataType::String(value.clone()))),
        Expr_::List(items) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                list.push(eval_read_only_arg(item, env)?.into_owned());
            }
            Ok(Cow::Owned(DataType::List(list)))
        }
        Expr_::Dict(map) => {
            let mut dict = HashMap::with_capacity(map.len());
            for (k, v) in map {
                dict.insert(k.clone(), eval_read_only_arg(v, env)?.into_owned());
            }
            Ok(Cow::Owned(DataType::Dict(dict)))
        }
        _ => unreachable!(),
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
            let val = interpret_expr(env, ds, *b, deadline)?;
            env.insert(var, val);
            Ok(DataType::None())
        }
        // Clone only when the variable may still be read later; last uses are
        // promoted to `MoveVar` by `mark_last_uses`.
        Var(var) => match env.get(&var) {
            Some(v) => Ok(v.clone()),
            None => Err(QueryError::VariableNotDefined(var.to_string())),
        },
        MoveVar(var) => match env.remove(&var) {
            Some(v) => Ok(v),
            None => Err(QueryError::VariableNotDefined(var)),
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
                let c = match c {
                    DataType::Bool(b) => b,
                    other => {
                        return Err(QueryError::InvalidType(format!(
                            "if condition must be a boolean, got {}",
                            other.describe()
                        )))
                    }
                };
                if c {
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
            // Borrow variables when every argument is a side-effect-free value
            // expression (atoms, lists, dicts). Arbitrary expressions may assign
            // to the environment, including rebinding the function itself, so
            // those retain the owned evaluation path.
            if let Expr_::List(exprs) = &e.node {
                if exprs.iter().all(is_read_only_arg) {
                    if let Some(DataType::ReadOnlyFunction(_, fun)) = env.get(&fname) {
                        let args: Result<Vec<Cow<'_, DataType>>, QueryError> = exprs
                            .iter()
                            .map(|expr| eval_read_only_arg(expr, env))
                            .collect();
                        return fun(args?, env, ds);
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
                    fun(args.into_iter().map(Cow::Owned).collect(), env, ds)
                }
                _ => Err(QueryError::InvalidType(fname.to_string())),
            }
        }
        List(list) => {
            let mut l = Vec::new();
            for entry in list {
                let res = interpret_expr(env, ds, entry, deadline)?;
                l.push(res);
            }
            Ok(DataType::List(l))
        }
        Dict(d) => {
            let mut dict = HashMap::new();
            // Plain variables go last, moved ones after all others: see
            // `mark_expr_last_uses`.
            let mut entries: Vec<_> = d.into_iter().collect();
            entries.sort_by_key(|(_, val)| match val.node {
                Expr_::MoveVar(_) => 2,
                Expr_::Var(_) => 1,
                _ => 0,
            });
            for (key, val_uninterpreted) in entries {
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
        fn check(
            args: Vec<Cow<'_, DataType>>,
            env: &VarEnv,
            _: &Datastore,
        ) -> Result<DataType, QueryError> {
            assert!(std::ptr::eq(args[0].as_ref(), env.get("events").unwrap()));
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
        fn check(
            args: Vec<Cow<'_, DataType>>,
            env: &VarEnv,
            _: &Datastore,
        ) -> Result<DataType, QueryError> {
            assert_eq!(
                args[0].as_ref(),
                &DataType::List(vec![DataType::Number(1.0)])
            );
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
        let mut event = aw_models::Event::default();
        event.duration = chrono::Duration::seconds(3);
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

    /// Runs `code` both through `interpret_prog` (with `mark_last_uses`) and
    /// through an unmarked `interpret_expr` loop, asserting identical output.
    fn assert_liveness_equivalent(code: &str, ds: &Datastore) -> DataType {
        let ti =
            TimeInterval::new_from_string("2000-01-01T00:00:00Z/2000-01-02T00:00:00Z").unwrap();
        let prog_opt = crate::parser::parse(crate::lexer::Lexer::new(code)).unwrap();
        let res_opt = interpret_prog(prog_opt, &ti, ds, None).unwrap();

        let prog_plain = crate::parser::parse(crate::lexer::Lexer::new(code)).unwrap();
        let mut env = init_env(&ti);
        for expr in prog_plain.stmts {
            interpret_expr(&mut env, ds, expr, None).unwrap();
        }
        let res_plain = env.remove("RETURN").unwrap();
        assert_eq!(res_opt, res_plain, "mismatch for program:\n{code}");
        res_opt
    }

    #[test]
    fn last_use_moves_preserve_semantics_across_control_flow_and_containers() {
        let ds = Datastore::new_in_memory(false);
        let bucket = aw_models::Bucket {
            bid: None,
            id: "b".to_string(),
            _type: "t".to_string(),
            client: "c".to_string(),
            hostname: "h".to_string(),
            created: Some(chrono::Utc::now()),
            data: serde_json::Map::new(),
            metadata: aw_models::BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        ds.create_bucket(&bucket).unwrap();
        let mut e1 = aw_models::Event {
            timestamp: "2000-01-01T01:00:00Z".parse().unwrap(),
            duration: chrono::Duration::seconds(5),
            ..Default::default()
        };
        e1.data
            .insert("app".into(), serde_json::Value::String("firefox".into()));
        let mut e2 = e1.clone();
        e2.timestamp = "2000-01-01T01:00:10Z".parse().unwrap();
        e2.duration = chrono::Duration::seconds(7);
        ds.insert_events("b", &[e1, e2]).unwrap();

        let programs = [
            // Self-reassignment and repeated uses in the same expression
            "x = [1, 2]; x = x + x; return x;",
            // Duplicate variable inside a single dict (unordered evaluation)
            "x = [1, 2]; RETURN = {\"a\": x, \"b\": x, \"c\": x + x};",
            // Disjoint variables in a dict (all movable)
            "a = [1]; b = [2]; RETURN = {\"a\": a, \"b\": b};",
            // TIMEINTERVAL read explicitly before implicit query_bucket read
            "ti = TIMEINTERVAL; ev = query_bucket(\"b\"); RETURN = {\"ti\": ti, \"n\": sum_durations(ev)};",
            // RETURN read again before program exit
            "RETURN = [1, 2]; y = RETURN; RETURN = [RETURN, y];",
            // if / elif / else where cond and branches share variables
            "x = [1]; if x == [1] { y = x + [2]; } else { y = x + [3]; } return y;",
            "x = [1]; if x == [2] { y = x + [2]; } elif x == [1] { y = x + [3]; } else { y = x; } return y;",
            "x = [1]; if False { y = x; } else { y = x + [4]; } return [x, y];",
            // Realistic pipeline: flood, merge_events_by_keys (read-only borrow with list literal),
            // alias call, computed-arg call, sum_durations, and final RETURN
            r#"
            events = flood(query_bucket("b"));
            m = merge_events_by_keys;
            by_app = m(events, ["app"]);
            doubled = merge_events_by_keys(events + events, ["app"]);
            total = sum_durations(events);
            RETURN = {"events": events, "by_app": by_app, "doubled": doubled, "total": total};
            "#,
        ];
        for code in programs {
            assert_liveness_equivalent(code, &ds);
        }
    }

    #[test]
    fn mark_last_uses_promotes_dead_vars_and_keeps_live_vars() {
        let code = r#"
            events = query_bucket("b");
            events = flood(events);
            a = merge_events_by_keys(events, ["app"]);
            RETURN = {"events": events, "a": a};
        "#;
        let mut prog = crate::parser::parse(crate::lexer::Lexer::new(code)).unwrap();
        mark_last_uses(&mut prog);

        // Statement 1: `events = flood(events);` -> `events` inside flood() is MoveVar
        match &prog.stmts[1].node {
            Expr_::Assign(var, rhs) => {
                assert_eq!(var, "events");
                match &rhs.node {
                    Expr_::Function(_, args) => match &args.node {
                        Expr_::List(items) => {
                            assert!(matches!(&items[0].node, Expr_::MoveVar(n) if n == "events"));
                        }
                        other => panic!("unexpected args: {other:?}"),
                    },
                    other => panic!("unexpected rhs: {other:?}"),
                }
            }
            other => panic!("unexpected stmt: {other:?}"),
        }

        // Statement 2: `a = merge_events_by_keys(events, ["app"]);` -> `events` is still live for RETURN
        match &prog.stmts[2].node {
            Expr_::Assign(_, rhs) => match &rhs.node {
                Expr_::Function(_, args) => match &args.node {
                    Expr_::List(items) => {
                        assert!(matches!(&items[0].node, Expr_::Var(n) if n == "events"));
                    }
                    other => panic!("unexpected args: {other:?}"),
                },
                other => panic!("unexpected rhs: {other:?}"),
            },
            other => panic!("unexpected stmt: {other:?}"),
        }

        // Statement 3: `RETURN = {"events": events, "a": a};` -> both promoted to MoveVar
        match &prog.stmts[3].node {
            Expr_::Assign(_, rhs) => match &rhs.node {
                Expr_::Dict(map) => {
                    assert!(matches!(&map["events"].node, Expr_::MoveVar(n) if n == "events"));
                    assert!(matches!(&map["a"].node, Expr_::MoveVar(n) if n == "a"));
                }
                other => panic!("unexpected rhs: {other:?}"),
            },
            other => panic!("unexpected stmt: {other:?}"),
        }
    }

    #[test]
    fn a_dict_moves_a_list_that_another_entry_also_reads() {
        let ds = Datastore::new_in_memory(false);
        let ti =
            TimeInterval::new_from_string("2000-01-01T00:00:00Z/2000-01-02T00:00:00Z").unwrap();
        // The entries of a dict have no order, so run it more than once.
        for _ in 0..20 {
            let code = r#"RETURN = {"events": e, "again": e, "sum": sum_durations(e),
                "apps": merge_events_by_keys(e, ["app"])};"#;
            let mut program = crate::parser::parse(crate::lexer::Lexer::new(code)).unwrap();
            mark_last_uses(&mut program);
            let mut env = init_env(&ti);
            env.insert("e".into(), DataType::List(vec![app_event(4), app_event(6)]));
            let original = first_app_ptr(&env["e"]);
            for stmt in program.stmts {
                interpret_expr(&mut env, &ds, stmt, None).unwrap();
            }
            let Some(DataType::Dict(result)) = env.remove("RETURN") else {
                panic!("expected a dict");
            };
            let moved = ["events", "again"]
                .iter()
                .filter(|key| first_app_ptr(&result[**key]) == original)
                .count();
            assert_eq!(moved, 1, "one entry takes the list, the other copies it");
            assert_eq!(result["events"], result["again"]);
            assert_eq!(result["sum"], DataType::Number(10.0));
        }
    }

    fn app_event(secs: i64) -> DataType {
        let mut event = aw_models::Event {
            duration: chrono::Duration::seconds(secs),
            ..Default::default()
        };
        event.data.insert("app".into(), serde_json::json!("vim"));
        DataType::Event(event)
    }

    fn first_app_ptr(events: &DataType) -> *const u8 {
        match events {
            DataType::List(items) => match &items[0] {
                DataType::Event(e) => e.data["app"].as_str().unwrap().as_ptr(),
                other => panic!("expected Event, got {other:?}"),
            },
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn merge_events_by_keys_borrows_a_variable_even_on_its_last_use() {
        let ds = Datastore::new_in_memory(false);
        let mut env = VarEnv::new();
        functions::fill_env(&mut env);
        env.insert(
            "events".into(),
            DataType::List(vec![app_event(4), app_event(6)]),
        );
        let code = r#"RETURN = merge_events_by_keys(events, ["app"]);"#;
        let mut program = crate::parser::parse(crate::lexer::Lexer::new(code)).unwrap();
        mark_last_uses(&mut program);
        // The owned path would evaluate this node with `env.remove`.
        assert!(format!("{program:?}").contains(r#"MoveVar("events")"#));
        for stmt in program.stmts {
            interpret_expr(&mut env, &ds, stmt, None).unwrap();
        }
        match &env["RETURN"] {
            DataType::List(items) => match items.as_slice() {
                [DataType::Event(e)] => assert_eq!(e.duration, chrono::Duration::seconds(10)),
                other => panic!("expected one Event, got {other:?}"),
            },
            other => panic!("expected List, got {other:?}"),
        }
        assert!(
            env.contains_key("events"),
            "argument was moved, not borrowed"
        );
    }

    #[test]
    fn merge_events_by_keys_moves_out_of_a_computed_argument() {
        fn check(
            args: Vec<Cow<'_, DataType>>,
            env: &VarEnv,
            ds: &Datastore,
        ) -> Result<DataType, QueryError> {
            let before = first_app_ptr(&args[0]);
            let Some(DataType::ReadOnlyFunction(_, merge)) = env.get("merge_events_by_keys") else {
                panic!("merge_events_by_keys is not read-only");
            };
            let merged = merge(args, env, ds)?;
            assert_eq!(first_app_ptr(&merged), before, "event was cloned");
            Ok(merged)
        }
        let ds = Datastore::new_in_memory(false);
        let mut env = VarEnv::new();
        functions::fill_env(&mut env);
        env.insert(
            "check".into(),
            DataType::ReadOnlyFunction("check".into(), check),
        );
        env.insert("a".into(), DataType::List(vec![app_event(4)]));
        env.insert("b".into(), DataType::List(vec![app_event(6)]));
        run(r#"return check(a + b, ["app"]);"#, &mut env, &ds);
    }

    #[test]
    fn a_wide_dict_is_marked_in_linear_time() {
        let n = 20_000;
        let vars: String = (0..n).map(|i| format!("v{i} = {i};")).collect();
        let fields: Vec<String> = (0..n).map(|i| format!(r#""k{i}": v{i}"#)).collect();
        let code = format!("{vars} RETURN = {{{}}};", fields.join(", "));
        let mut program = crate::parser::parse(crate::lexer::Lexer::new(&code)).unwrap();
        let start = Instant::now();
        mark_last_uses(&mut program);
        // Quadratic marking needs 4e8 name copies here, minutes in a debug build.
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        match &program.stmts.last().unwrap().node {
            Expr_::Assign(_, rhs) => match &rhs.node {
                Expr_::Dict(map) => {
                    assert!(map.values().all(|v| matches!(v.node, Expr_::MoveVar(_))))
                }
                other => panic!("unexpected rhs: {other:?}"),
            },
            other => panic!("unexpected stmt: {other:?}"),
        }
    }

    /// Randomized differential test: generated programs reuse a few variables
    /// across lists, dicts, nested calls, `if`/`elif`/`else`, aliases and
    /// `return`. The marked program must return the same value or the same
    /// error as an unmarked run of the identical (cloned) AST, so dict
    /// iteration order is the same on both sides.
    #[test]
    fn last_use_moves_match_unmarked_on_random_programs() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self, n: u64) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0 % n
            }
        }
        fn var(r: &mut Rng) -> String {
            // Mostly event lists, so calls succeed; `undef` exercises the error path.
            [
                "v0",
                "v0",
                "v1",
                "v2",
                "e",
                "e",
                "RETURN",
                "TIMEINTERVAL",
                "undef",
            ][r.next(9) as usize]
                .into()
        }
        fn expr(r: &mut Rng, depth: u32) -> String {
            let n = if depth == 0 { 4 } else { 13 };
            let d = depth.saturating_sub(1);
            match r.next(n) {
                0 | 1 => var(r),
                2 => "[1]".into(),
                3 => "\"s\"".into(),
                4 => format!("[{}, {}]", expr(r, d), expr(r, d)),
                5 => format!(
                    "{{\"a\": {}, \"b\": {}, \"c\": {}}}",
                    expr(r, d),
                    expr(r, d),
                    expr(r, d)
                ),
                6 | 7 => format!("{} + {}", expr(r, d), expr(r, d)),
                8 => format!("flood({})", expr(r, d)),
                9 => format!("merge_events_by_keys({}, [\"app\"])", expr(r, d)),
                10 => format!("m({}, [\"app\"])", expr(r, d)),
                11 => format!("sum_durations({})", expr(r, d)),
                _ => "query_bucket(\"b\")".into(),
            }
        }
        fn stmt(r: &mut Rng, depth: u32) -> String {
            let n = if depth == 0 { 4 } else { 6 };
            match r.next(n) {
                0 | 1 => format!(
                    "{} = {};",
                    ["v0", "v1", "v2", "e"][r.next(4) as usize],
                    expr(r, 2)
                ),
                2 => format!("return {};", expr(r, 2)),
                3 => format!("RETURN = {};", expr(r, 2)),
                4 => "m = merge_events_by_keys;".into(),
                _ => {
                    let mut s = format!(
                        "if {} == {} {{ {} }}",
                        expr(r, 1),
                        expr(r, 1),
                        block(r, depth - 1)
                    );
                    if r.next(2) == 0 {
                        s += &format!(
                            " elif {} == {} {{ {} }}",
                            expr(r, 1),
                            expr(r, 1),
                            block(r, depth - 1)
                        );
                    }
                    if r.next(2) == 0 {
                        s += &format!(" else {{ {} }}", block(r, depth - 1));
                    }
                    s
                }
            }
        }
        fn block(r: &mut Rng, depth: u32) -> String {
            (0..1 + r.next(3))
                .map(|_| stmt(r, depth))
                .collect::<Vec<_>>()
                .join(" ")
        }

        let ds = Datastore::new_in_memory(false);
        let bucket = aw_models::Bucket {
            bid: None,
            id: "b".to_string(),
            _type: "t".to_string(),
            client: "c".to_string(),
            hostname: "h".to_string(),
            created: Some(chrono::Utc::now()),
            data: serde_json::Map::new(),
            metadata: aw_models::BucketMetadata::default(),
            events: None,
            last_updated: None,
        };
        ds.create_bucket(&bucket).unwrap();
        let mut e1 = aw_models::Event {
            timestamp: "2000-01-01T01:00:00Z".parse().unwrap(),
            duration: chrono::Duration::seconds(5),
            ..Default::default()
        };
        e1.data.insert("app".into(), serde_json::json!("firefox"));
        let mut e2 = e1.clone();
        e2.timestamp = "2000-01-01T01:00:10Z".parse().unwrap();
        ds.insert_events("b", &[e1, e2]).unwrap();
        let ti =
            TimeInterval::new_from_string("2000-01-01T00:00:00Z/2000-01-02T00:00:00Z").unwrap();

        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut ok, mut err) = (0, 0);
        for _ in 0..5000 {
            let code = format!(
                "e = query_bucket(\"b\"); v0 = e; v1 = [1]; v2 = e; RETURN = e; \
                 m = merge_events_by_keys; {} {}",
                block(&mut rng, 2),
                block(&mut rng, 2)
            );
            let prog = crate::parser::parse(crate::lexer::Lexer::new(&code)).unwrap();
            let plain_stmts = prog.stmts.clone();
            let marked = interpret_prog(prog, &ti, &ds, None).map_err(|e| format!("{e:?}"));
            let mut env = init_env(&ti);
            let plain = plain_stmts
                .into_iter()
                .try_for_each(|s| interpret_expr(&mut env, &ds, s, None).map(|_| ()))
                .and_then(|()| env.remove("RETURN").ok_or(QueryError::EmptyQuery()))
                .map_err(|e| format!("{e:?}"));
            match (&marked, &plain) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "value mismatch for:\n{code}"),
                (Err(a), Err(b)) => assert_eq!(a, b, "error mismatch for:\n{code}"),
                _ => panic!("outcome mismatch for:\n{code}\nmarked: {marked:?}\nplain: {plain:?}"),
            }
            if marked.is_ok() {
                ok += 1;
            } else {
                err += 1;
            }
        }
        // Keep the generator honest: both outcomes must be well represented.
        assert!(ok > 400 && err > 400, "ok={ok} err={err}");
    }
}
